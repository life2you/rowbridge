//! 低成本走索引定位表主键最小/最大 ID（`locate_pk_range`）。
//!
//! 面向生产大表（数千万行）设计：
//! - 执行前先校验 `filter` 为纯只读条件表达式（禁止子查询/多语句/写操作）；
//! - 先跑 `EXPLAIN SELECT MIN(pk), MAX(pk)` 检查执行计划，默认硬拦截 `type=ALL`（全表扫描）、
//!   `type=index`（全索引扫描）、未命中索引以及预估扫描行数超阈值的查询；
//! - InnoDB 二级索引叶子节点天然携带主键，条件命中索引列时走 `Using index` 纯覆盖索引不回表；
//! - 查询前开启会话级只读事务与语句超时保护（默认 8s），避免影响生产只读库负载；
//! - 无论放行还是拦截，都附带表上所有可用索引清单与改写建议，方便 AI Agent 迭代收敛条件。

use std::collections::BTreeMap;
use std::time::Instant;

use mysql_async::prelude::*;
use mysql_async::{Row, Value};
use serde::{Deserialize, Serialize};

use crate::introspect::{self, IndexInfo};
use crate::preflight::apply_stmt_timeout;
use crate::value::{qualified, quote_ident, value_as_i128, value_to_display};
use crate::{Error, Result};

/// 默认 EXPLAIN 预估扫描行数安全上限。
pub const DEFAULT_MAX_EXPLAIN_ROWS: u64 = 500_000;
/// 默认语句级超时（毫秒）。
pub const DEFAULT_LOCATE_TIMEOUT_MS: u64 = 8_000;
/// 最大允许超时（毫秒）。
pub const MAX_LOCATE_TIMEOUT_MS: u64 = 30_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocatePkRangeRequest {
    pub schema: String,
    pub table: String,
    /// 可选 SQL WHERE 条件表达式（不含 `WHERE` 关键字），例如 `create_time >= '2026-11-01' AND create_time < '2026-11-08'`
    #[serde(default)]
    pub filter: Option<String>,
    /// 可选强制指定索引名（如 `idx_create_time`），将校验该索引存在并通过 `FORCE INDEX` 避免优化器误选全表扫描
    #[serde(default)]
    pub index_hint: Option<String>,
    /// EXPLAIN 预估扫描行数上限（默认 500,000）
    #[serde(default)]
    pub max_explain_rows: Option<u64>,
    /// 是否放行全表扫描/全索引扫描（默认 false，强烈建议保持 false）
    #[serde(default)]
    pub allow_full_scan: bool,
    /// 仅跑 EXPLAIN 与索引诊断，不执行真实查询
    #[serde(default)]
    pub dry_run: bool,
    /// 单句超时毫秒数（默认 8000，上限 30000）
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TableIndexSummary {
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExplainPlan {
    pub access_type: Option<String>,
    pub possible_keys: Option<String>,
    pub key: Option<String>,
    pub key_len: Option<String>,
    pub rows: Option<u64>,
    pub filtered: Option<f64>,
    pub extra: Option<String>,
    pub index_used: bool,
    pub covering_index: bool,
    pub const_optimized: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocatePkRangeReport {
    pub schema: String,
    pub table: String,
    pub pk_column: String,
    pub pk_type: String,
    pub pk_unsigned: bool,
    pub filter: Option<String>,
    pub index_hint: Option<String>,
    pub table_rows_estimate: u64,
    pub executed: bool,
    pub blocked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_reason: Option<String>,
    pub empty: bool,
    pub min_id: Option<String>,
    pub max_id: Option<String>,
    /// 闭区间 `[min_id, max_id]` 主键跨度（`max - min + 1`），用于评估主键空间稀疏度
    pub pk_span: Option<u128>,
    pub explain: ExplainPlan,
    pub available_indexes: Vec<TableIndexSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_sync_table: Option<serde_json::Value>,
    pub elapsed_ms: u64,
}

/// 静态校验 `filter` 为纯只读 WHERE 条件表达式，拦截多语句、注释、写操作和子查询。
pub fn validate_filter_expr(filter: &str) -> std::result::Result<(), String> {
    let trimmed = filter.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.len() > 2048 {
        return Err("filter 表达式过长（上限 2048 字节）".into());
    }

    // 扫描并剥离引号字面量，同时拒绝注释与分号
    let bytes = trimmed.as_bytes();
    let mut cleaned = String::with_capacity(trimmed.len());
    let mut i = 0usize;
    let mut in_quote: Option<u8> = None;

    while i < bytes.len() {
        let b = bytes[i];
        let next = if i + 1 < bytes.len() {
            Some(bytes[i + 1])
        } else {
            None
        };

        if let Some(q) = in_quote {
            if b == b'\\' && q != b'`' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                if next == Some(q) {
                    i += 2;
                    continue;
                }
                in_quote = None;
            }
            i += 1;
            continue;
        }

        if b == b';' {
            return Err("filter 禁止包含分号 `;`（不允许拼接多语句）".into());
        }
        if b == b'#' || (b == b'-' && next == Some(b'-')) || (b == b'/' && next == Some(b'*')) {
            return Err("filter 禁止包含 SQL 注释（`--` / `/*` / `#`）".into());
        }
        if b == b'\'' || b == b'"' || b == b'`' {
            in_quote = Some(b);
            cleaned.push(' ');
            i += 1;
            continue;
        }

        cleaned.push(b as char);
        i += 1;
    }

    if in_quote.is_some() {
        return Err("filter 包含未闭合的引号".into());
    }

    let upper = cleaned.to_ascii_uppercase();
    // 按标识符边界分词检测禁止关键字（禁止子查询、写操作、锁、耗时函数等）
    let forbidden_tokens = [
        "SELECT",
        "UNION",
        "INSERT",
        "UPDATE",
        "DELETE",
        "REPLACE",
        "ALTER",
        "DROP",
        "CREATE",
        "TRUNCATE",
        "CALL",
        "DO",
        "HANDLER",
        "LOAD",
        "INTO",
        "OUTFILE",
        "DUMPFILE",
        "LOCK",
        "UNLOCK",
        "GRANT",
        "REVOKE",
        "SET",
        "SLEEP",
        "BENCHMARK",
        "LOAD_FILE",
        "GET_LOCK",
        "RELEASE_LOCK",
    ];

    let mut token = String::new();
    let mut prev_token = String::new();
    let check_token = |tok: &str, prev: &str| -> std::result::Result<(), String> {
        if tok.is_empty() {
            return Ok(());
        }
        if forbidden_tokens.contains(&tok) {
            return Err(format!("filter 不允许包含关键字 `{tok}`"));
        }
        if prev == "FOR" && (tok == "UPDATE" || tok == "SHARE") {
            return Err(format!("filter 不允许包含加锁子句 `FOR {tok}`"));
        }
        Ok(())
    };

    for ch in upper.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            token.push(ch);
        } else {
            check_token(&token, &prev_token)?;
            if !token.is_empty() {
                prev_token = std::mem::take(&mut token);
            }
        }
    }
    check_token(&token, &prev_token)?;

    // 禁止用户误带开头的 WHERE 关键字
    if let Some(first) = upper.split_whitespace().next() {
        if first == "WHERE" {
            return Err("filter 不要包含开头的 `WHERE` 关键字，请直接填写条件表达式".into());
        }
    }

    Ok(())
}

/// 将 `information_schema.STATISTICS` 扁平索引列表聚合成按列顺序排列的索引摘要。
pub fn summarize_indexes(indexes: &[IndexInfo]) -> Vec<TableIndexSummary> {
    let mut grouped: BTreeMap<String, (bool, Vec<(u32, String)>)> = BTreeMap::new();
    for idx in indexes {
        let entry = grouped
            .entry(idx.name.clone())
            .or_insert_with(|| (!idx.non_unique, Vec::new()));
        entry.1.push((idx.seq, idx.column.clone()));
    }
    let mut out = Vec::with_capacity(grouped.len());
    // PRIMARY 排在最前面，其余按字母序
    if let Some((unique, mut cols)) = grouped.remove("PRIMARY") {
        cols.sort_by_key(|(seq, _)| *seq);
        out.push(TableIndexSummary {
            name: "PRIMARY".into(),
            columns: cols.into_iter().map(|(_, c)| c).collect(),
            unique,
        });
    }
    for (name, (unique, mut cols)) in grouped {
        cols.sort_by_key(|(seq, _)| *seq);
        out.push(TableIndexSummary {
            name,
            columns: cols.into_iter().map(|(_, c)| c).collect(),
            unique,
        });
    }
    out
}

/// 执行低成本索引主键边界定位。
pub async fn locate_pk_range(
    conn: &mut mysql_async::Conn,
    req: &LocatePkRangeRequest,
) -> Result<LocatePkRangeReport> {
    let started = Instant::now();
    let schema = req.schema.trim();
    let table = req.table.trim();
    if schema.is_empty() || table.is_empty() {
        return Err(Error::Config("schema 与 table 均不能为空".into()));
    }

    let filter = req
        .filter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    if let Some(f) = filter.as_deref() {
        validate_filter_expr(f).map_err(Error::Config)?;
    }

    let index_hint = req
        .index_hint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    let max_explain_rows = req
        .max_explain_rows
        .unwrap_or(DEFAULT_MAX_EXPLAIN_ROWS)
        .max(1);
    let timeout_ms = req
        .timeout_ms
        .unwrap_or(DEFAULT_LOCATE_TIMEOUT_MS)
        .clamp(500, MAX_LOCATE_TIMEOUT_MS);

    let detail = introspect::table_detail(conn, schema, table).await?;
    let pk_col = detail.pk_column()?;
    let pk_name = pk_col.name.clone();
    let pk_type = pk_col.column_type.clone();
    let pk_unsigned = detail.is_unsigned_pk();
    let available_indexes = summarize_indexes(&detail.indexes);
    let table_rows_estimate = introspect::estimate_rows(conn, schema, table).await?;
    let is_mariadb = introspect::is_mariadb(conn).await.unwrap_or(false);

    if let Some(hint) = index_hint.as_deref() {
        let exists = available_indexes
            .iter()
            .any(|idx| idx.name.eq_ignore_ascii_case(hint));
        if !exists {
            let names: Vec<&str> = available_indexes.iter().map(|i| i.name.as_str()).collect();
            return Err(Error::Config(format!(
                "表 {schema}.{table} 不存在索引 `{hint}`（可用索引: {}）",
                names.join(", ")
            )));
        }
    }

    let select_sql = build_min_max_sql(
        schema,
        table,
        &pk_name,
        index_hint.as_deref(),
        filter.as_deref(),
    );
    let explain_sql = format!("EXPLAIN {select_sql}");

    let explain_rows: Vec<Row> = conn.query(&explain_sql).await?;
    let explain = parse_explain_plan(&explain_rows);
    let (blocked, block_reason, mut warnings) = evaluate_explain_safety(
        &explain,
        filter.is_some(),
        max_explain_rows,
        req.allow_full_scan,
        &available_indexes,
    );

    if blocked || req.dry_run {
        return Ok(LocatePkRangeReport {
            schema: schema.to_string(),
            table: table.to_string(),
            pk_column: pk_name,
            pk_type,
            pk_unsigned,
            filter,
            index_hint,
            table_rows_estimate,
            executed: false,
            blocked,
            block_reason,
            empty: false,
            min_id: None,
            max_id: None,
            pk_span: None,
            explain,
            available_indexes,
            warnings,
            suggested_sync_table: None,
            elapsed_ms: started.elapsed().as_millis() as u64,
        });
    }

    // 显式开启会话级只读事务 + 语句超时，执行结束后恢复
    let _ = conn.query_drop("SET SESSION TRANSACTION READ ONLY").await;
    let applied_timeout = apply_stmt_timeout(conn, is_mariadb, timeout_ms).await;
    let query_res: std::result::Result<Option<Row>, _> = conn.query_first(&select_sql).await;
    if applied_timeout {
        let _ = apply_stmt_timeout(conn, is_mariadb, 0).await;
    }
    let row = query_res?;

    let (min_val, max_val) = match row {
        Some(mut r) => (
            r.take::<Option<Value>, _>(0)
                .flatten()
                .filter(|v| !matches!(v, Value::NULL)),
            r.take::<Option<Value>, _>(1)
                .flatten()
                .filter(|v| !matches!(v, Value::NULL)),
        ),
        None => (None, None),
    };

    let min_id = min_val.as_ref().map(value_to_display);
    let max_id = max_val.as_ref().map(value_to_display);
    let pk_span = compute_pk_span(min_val.as_ref(), max_val.as_ref());
    let empty = min_id.is_none() || max_id.is_none();

    if let (Some(span), Some(est_rows)) = (pk_span, explain.rows) {
        if filter.is_some() && span > est_rows.max(1_000) as u128 * 10 {
            warnings.push(format!(
                "定位到的主键区间跨度较大（{span}），远高于条件预估命中行数（约 {est_rows} 行）；调用 sync_tables 时建议同时传入 start_id、end_id 与 filter，避免同步区间内无关记录"
            ));
        }
    }

    let suggested_sync_table = if !empty {
        let mut obj = serde_json::Map::new();
        obj.insert("table".into(), serde_json::Value::String(table.to_string()));
        if let Some(min_s) = &min_id {
            obj.insert("start_id".into(), serde_json::Value::String(min_s.clone()));
        }
        if let Some(max_s) = &max_id {
            obj.insert("end_id".into(), serde_json::Value::String(max_s.clone()));
        }
        if let Some(f) = &filter {
            obj.insert("filter".into(), serde_json::Value::String(f.clone()));
        }
        Some(serde_json::Value::Object(obj))
    } else {
        None
    };

    Ok(LocatePkRangeReport {
        schema: schema.to_string(),
        table: table.to_string(),
        pk_column: pk_name,
        pk_type,
        pk_unsigned,
        filter,
        index_hint,
        table_rows_estimate,
        executed: true,
        blocked: false,
        block_reason: None,
        empty,
        min_id,
        max_id,
        pk_span,
        explain,
        available_indexes,
        warnings,
        suggested_sync_table,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

pub fn build_min_max_sql(
    schema: &str,
    table: &str,
    pk: &str,
    index_hint: Option<&str>,
    filter: Option<&str>,
) -> String {
    let tbl = qualified(schema, table);
    let pkq = quote_ident(pk);
    let force_clause = match index_hint {
        Some(idx) if !idx.trim().is_empty() => format!(" FORCE INDEX ({})", quote_ident(idx.trim())),
        _ => String::new(),
    };
    let where_clause = match filter {
        Some(f) if !f.trim().is_empty() => format!(" WHERE ({})", f.trim()),
        _ => String::new(),
    };
    format!("SELECT MIN({pkq}), MAX({pkq}) FROM {tbl}{force_clause}{where_clause}")
}

fn compute_pk_span(min_val: Option<&Value>, max_val: Option<&Value>) -> Option<u128> {
    let min_i = value_as_i128(min_val?)?;
    let max_i = value_as_i128(max_val?)?;
    if max_i < min_i {
        return Some(0);
    }
    Some(max_i.abs_diff(min_i).saturating_add(1))
}

fn row_val_ci<'a>(row: &'a Row, col_name: &str) -> Option<&'a Value> {
    for (idx, col) in row.columns_ref().iter().enumerate() {
        if col.name_str().eq_ignore_ascii_case(col_name) {
            return row.as_ref(idx).filter(|v| !matches!(v, Value::NULL));
        }
    }
    None
}

fn row_string_ci(row: &Row, col_name: &str) -> Option<String> {
    row_val_ci(row, col_name)
        .map(value_to_display)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn row_u64_ci(row: &Row, col_name: &str) -> Option<u64> {
    let v = row_val_ci(row, col_name)?;
    value_as_i128(v).and_then(|n| u64::try_from(n).ok())
}

fn row_f64_ci(row: &Row, col_name: &str) -> Option<f64> {
    let v = row_val_ci(row, col_name)?;
    match v {
        Value::Float(f) => Some(*f as f64),
        Value::Double(d) => Some(*d),
        Value::Int(i) => Some(*i as f64),
        Value::UInt(u) => Some(*u as f64),
        Value::Bytes(b) => std::str::from_utf8(b).ok()?.trim().parse::<f64>().ok(),
        _ => None,
    }
}

pub fn is_const_optimized_extra(extra: Option<&str>) -> bool {
    let Some(e) = extra else {
        return false;
    };
    let lower = e.to_ascii_lowercase();
    lower.contains("select tables optimized away")
        || lower.contains("impossible where")
        || lower.contains("no matching min/max row")
        || lower.contains("no matching row in const table")
}

pub fn is_covering_index_extra(extra: Option<&str>) -> bool {
    if is_const_optimized_extra(extra) {
        return true;
    }
    let Some(e) = extra else {
        return false;
    };
    e.split(';')
        .any(|part| part.trim().eq_ignore_ascii_case("using index"))
}

fn parse_explain_plan(rows: &[Row]) -> ExplainPlan {
    let Some(first) = rows.first() else {
        return ExplainPlan {
            access_type: None,
            possible_keys: None,
            key: None,
            key_len: None,
            rows: None,
            filtered: None,
            extra: None,
            index_used: false,
            covering_index: false,
            const_optimized: false,
        };
    };

    let access_type = row_string_ci(first, "type");
    let possible_keys = row_string_ci(first, "possible_keys");
    let key = row_string_ci(first, "key");
    let key_len = row_string_ci(first, "key_len");
    let est_rows = row_u64_ci(first, "rows");
    let filtered = row_f64_ci(first, "filtered");
    let extra = row_string_ci(first, "Extra");

    let const_optimized = is_const_optimized_extra(extra.as_deref());
    let covering_index = is_covering_index_extra(extra.as_deref());
    let index_used = const_optimized || key.is_some();

    ExplainPlan {
        access_type,
        possible_keys,
        key,
        key_len,
        rows: est_rows,
        filtered,
        extra,
        index_used,
        covering_index,
        const_optimized,
    }
}

/// 根据 EXPLAIN 计划判定是否属于低成本索引查询；拦截全表扫描、全索引扫描与超大扫描。
pub fn evaluate_explain_safety(
    plan: &ExplainPlan,
    has_filter: bool,
    max_explain_rows: u64,
    allow_full_scan: bool,
    available_indexes: &[TableIndexSummary],
) -> (bool, Option<String>, Vec<String>) {
    let mut warnings = Vec::new();
    let idx_hint_text = format_index_suggestions(available_indexes);

    if plan.const_optimized {
        return (false, None, warnings);
    }

    let access_lower = plan
        .access_type
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();

    // 1) 全表扫描（type=ALL）或未命中任何索引
    let is_full_table_scan = access_lower == "all" || plan.key.is_none();
    if is_full_table_scan {
        let reason = format!(
            "EXPLAIN 判定为全表扫描或未命中索引（type={}, key={}, rows={}），已拦截以保护数据库负载。请改写 filter 以命中索引最左前缀（避免对索引列套函数或隐式类型转换），或传入 index_hint；若确认是小表可显式传 allow_full_scan=true。{}",
            plan.access_type.as_deref().unwrap_or("NULL"),
            plan.key.as_deref().unwrap_or("NULL"),
            plan.rows.map(|r| r.to_string()).unwrap_or_else(|| "NULL".into()),
            idx_hint_text
        );
        if allow_full_scan {
            warnings.push(format!("已显式放行全表扫描：{reason}"));
        } else {
            return (true, Some(reason), warnings);
        }
    }

    // 2) 全索引扫描（type=index）：带过滤条件时等于扫完整棵二级/主键索引树，在大表上同样极慢
    let is_full_index_scan = access_lower == "index";
    if is_full_index_scan && has_filter {
        let reason = format!(
            "EXPLAIN 判定为全索引扫描（type=index, key={}, rows={}），未按索引范围或等值收敛条件，已拦截。请检查 filter 是否满足索引最左前缀或缩小条件范围；若确认是小表可显式传 allow_full_scan=true。{}",
            plan.key.as_deref().unwrap_or("NULL"),
            plan.rows.map(|r| r.to_string()).unwrap_or_else(|| "NULL".into()),
            idx_hint_text
        );
        if allow_full_scan {
            warnings.push(format!("已显式放行全索引扫描：{reason}"));
        } else {
            return (true, Some(reason), warnings);
        }
    }

    // 3) 预估扫描行数超过安全上限
    if let Some(est_rows) = plan.rows {
        if est_rows > max_explain_rows {
            let reason = format!(
                "EXPLAIN 预估扫描行数约 {est_rows} 行，超过安全上限 {max_explain_rows} 行（type={}, key={}）。请缩小时间窗口/过滤范围，或使用更具选择性的索引条件；如确需扫描更大范围可调高 max_explain_rows。{}",
                plan.access_type.as_deref().unwrap_or("NULL"),
                plan.key.as_deref().unwrap_or("NULL"),
                idx_hint_text
            );
            return (true, Some(reason), warnings);
        }
    }

    // 4) 放行但未走覆盖索引时给温和提示
    if has_filter && !plan.covering_index && !is_full_table_scan {
        warnings.push(format!(
            "已命中索引 {}（type={}），但条件含索引外字段需要回表（Extra={}）；如仅按索引列定位边界可走纯覆盖索引进一步降本",
            plan.key.as_deref().unwrap_or("unknown"),
            plan.access_type.as_deref().unwrap_or("unknown"),
            plan.extra.as_deref().unwrap_or("-")
        ));
    }

    (false, None, warnings)
}

fn format_index_suggestions(indexes: &[TableIndexSummary]) -> String {
    if indexes.is_empty() {
        return String::new();
    }
    let list = indexes
        .iter()
        .map(|idx| format!("{}({})", idx.name, idx.columns.join(",")))
        .collect::<Vec<_>>()
        .join("; ");
    format!(" 可用索引：{list}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_filter_accepts_safe_predicates() {
        assert!(validate_filter_expr("").is_ok());
        assert!(validate_filter_expr(
            "created_at >= '2026-11-01 00:00:00' AND created_at < '2026-11-08 00:00:00'"
        )
        .is_ok());
        assert!(validate_filter_expr("shop_id IN (1, 2, 3) AND status != 'deleted'").is_ok());
        // 引号内的关键字不应误拦
        assert!(validate_filter_expr("remark = 'DELETE; SELECT 1 -- ok'").is_ok());
        assert!(validate_filter_expr("is_deleted = 0 AND update_time >= '2026-01-01'").is_ok());
    }

    #[test]
    fn validate_filter_rejects_unsafe_sql() {
        assert!(validate_filter_expr("status = 1; DROP TABLE orders").is_err());
        assert!(validate_filter_expr("status = 1 -- comment").is_err());
        assert!(validate_filter_expr("status = 1 /* comment */").is_err());
        assert!(validate_filter_expr("id IN (SELECT id FROM other)").is_err());
        assert!(validate_filter_expr("status = 1 UNION SELECT 1").is_err());
        assert!(validate_filter_expr("SLEEP(5) = 0").is_err());
        assert!(validate_filter_expr("WHERE status = 1").is_err());
        assert!(validate_filter_expr("status = 'unterminated").is_err());
    }

    #[test]
    fn evaluate_explain_allows_covering_range_and_const_optimized() {
        let indexes = vec![
            TableIndexSummary {
                name: "PRIMARY".into(),
                columns: vec!["id".into()],
                unique: true,
            },
            TableIndexSummary {
                name: "idx_created_at".into(),
                columns: vec!["created_at".into()],
                unique: false,
            },
        ];

        // 1) 无 filter 时 Select tables optimized away 直接放行
        let const_plan = ExplainPlan {
            access_type: None,
            possible_keys: None,
            key: None,
            key_len: None,
            rows: None,
            filtered: None,
            extra: Some("Select tables optimized away".into()),
            index_used: true,
            covering_index: true,
            const_optimized: true,
        };
        let (blocked, reason, warnings) =
            evaluate_explain_safety(&const_plan, false, 500_000, false, &indexes);
        assert!(!blocked);
        assert!(reason.is_none());
        assert!(warnings.is_empty());

        // 2) 二级索引范围扫描 + Using index（InnoDB 覆盖主键）直接放行且无回表警告
        let covering_range = ExplainPlan {
            access_type: Some("range".into()),
            possible_keys: Some("idx_created_at".into()),
            key: Some("idx_created_at".into()),
            key_len: Some("5".into()),
            rows: Some(12_000),
            filtered: Some(100.0),
            extra: Some("Using where; Using index".into()),
            index_used: true,
            covering_index: true,
            const_optimized: false,
        };
        let (blocked, reason, warnings) =
            evaluate_explain_safety(&covering_range, true, 500_000, false, &indexes);
        assert!(!blocked);
        assert!(reason.is_none());
        assert!(warnings.is_empty());
    }

    #[test]
    fn evaluate_explain_blocks_full_table_full_index_and_oversized_scans() {
        let indexes = vec![TableIndexSummary {
            name: "idx_created_at".into(),
            columns: vec!["created_at".into()],
            unique: false,
        }];

        // 1) 全表扫描 type=ALL -> 硬拦截
        let full_table = ExplainPlan {
            access_type: Some("ALL".into()),
            possible_keys: None,
            key: None,
            key_len: None,
            rows: Some(66_000_000),
            filtered: Some(10.0),
            extra: Some("Using where".into()),
            index_used: false,
            covering_index: false,
            const_optimized: false,
        };
        let (blocked, reason, _) =
            evaluate_explain_safety(&full_table, true, 500_000, false, &indexes);
        assert!(blocked);
        assert!(reason.unwrap().contains("idx_created_at"));

        // 2) 全索引扫描 type=index（带 filter 未走范围收敛）-> 硬拦截
        let full_index = ExplainPlan {
            access_type: Some("index".into()),
            possible_keys: None,
            key: Some("idx_created_at".into()),
            key_len: Some("5".into()),
            rows: Some(200_000),
            filtered: Some(10.0),
            extra: Some("Using where; Using index".into()),
            index_used: true,
            covering_index: true,
            const_optimized: false,
        };
        let (blocked, _, _) =
            evaluate_explain_safety(&full_index, true, 500_000, false, &indexes);
        assert!(blocked);

        // 3) 命中 range 但预估行数超过 max_explain_rows -> 硬拦截
        let huge_range = ExplainPlan {
            access_type: Some("range".into()),
            possible_keys: Some("idx_created_at".into()),
            key: Some("idx_created_at".into()),
            key_len: Some("5".into()),
            rows: Some(2_500_000),
            filtered: Some(100.0),
            extra: Some("Using where; Using index".into()),
            index_used: true,
            covering_index: true,
            const_optimized: false,
        };
        let (blocked, reason, _) =
            evaluate_explain_safety(&huge_range, true, 500_000, false, &indexes);
        assert!(blocked);
        assert!(reason.unwrap().contains("超过安全上限"));
    }

    #[test]
    fn covering_index_detection_distinguishes_icp_from_using_index() {
        assert!(is_covering_index_extra(Some("Using where; Using index")));
        assert!(is_covering_index_extra(Some("Using index")));
        assert!(is_covering_index_extra(Some("Select tables optimized away")));
        assert!(!is_covering_index_extra(Some("Using index condition")));
        assert!(!is_covering_index_extra(Some("Using where")));
    }

    #[test]
    fn build_min_max_sql_formats_hint_and_filter() {
        assert_eq!(
            build_min_max_sql("erp", "orders", "id", None, None),
            "SELECT MIN(`id`), MAX(`id`) FROM `erp`.`orders`"
        );
        assert_eq!(
            build_min_max_sql(
                "erp",
                "orders",
                "id",
                Some("idx_created_at"),
                Some("created_at >= '2026-11-01'")
            ),
            "SELECT MIN(`id`), MAX(`id`) FROM `erp`.`orders` FORCE INDEX (`idx_created_at`) WHERE (created_at >= '2026-11-01')"
        );
    }

    #[test]
    fn compute_pk_span_handles_signed_and_unsigned() {
        assert_eq!(
            compute_pk_span(Some(&Value::Int(-10)), Some(&Value::Int(10))),
            Some(21)
        );
        assert_eq!(
            compute_pk_span(Some(&Value::UInt(100)), Some(&Value::UInt(100))),
            Some(1)
        );
        assert_eq!(compute_pk_span(None, Some(&Value::Int(10))), None);
    }
}
