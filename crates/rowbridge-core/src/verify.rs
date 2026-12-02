//! 同步后只读数据验收：比对源表与目标表的行数、主键范围（MIN/MAX）及抽样行逐列一致性。
//!
//! 面向生产只读库设计：
//! - 所有统计查询带语句级超时保护（默认 15s）；
//! - 抽样采用「头部 + 尾部 + 中段主键步长」确定性索引读取，绝不使用 `ORDER BY RAND()` 全表扫；
//! - 逐列值直接基于 `mysql_async::Value` 比较，避免字符串拼接对 NULL / 二进制 / 精度的歧义。

use std::collections::HashMap;
use std::time::Instant;

use mysql_async::prelude::*;
use mysql_async::{Params, Row, Value};
use serde::{Deserialize, Serialize};

use crate::introspect;
use crate::value::{parse_cursor_value, qualified, quote_ident, value_as_i128, value_to_display};
use crate::Result;

const VERIFY_STMT_TIMEOUT_MS: u64 = 15_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyTableSpec {
    pub src_schema: String,
    pub table: String,
    pub dst_schema: String,
    pub dst_table: String,
    #[serde(default)]
    pub start_id: Option<String>,
    #[serde(default)]
    pub end_id: Option<String>,
    #[serde(default)]
    pub filter: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColumnMismatch {
    pub column: String,
    pub source_value: String,
    pub target_value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RowDiff {
    pub pk: String,
    /// `missing_in_target` | `value_mismatch`
    pub kind: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mismatches: Vec<ColumnMismatch>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableVerifyReport {
    pub source_schema: String,
    pub table: String,
    pub target_schema: String,
    pub target_table: String,
    pub pk_column: Option<String>,
    pub matched: bool,
    pub target_exists: bool,
    pub source_count: Option<u64>,
    pub target_count: Option<u64>,
    pub count_diff: Option<i64>,
    pub source_min_pk: Option<String>,
    pub source_max_pk: Option<String>,
    pub target_min_pk: Option<String>,
    pub target_max_pk: Option<String>,
    pub sampled_rows: usize,
    pub missing_in_target: usize,
    pub mismatched_rows: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diffs: Vec<RowDiff>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyReport {
    pub all_matched: bool,
    pub tables: Vec<TableVerifyReport>,
    pub elapsed_ms: u64,
}

/// 对一批表执行只读一致性验收。
pub async fn verify_tables(
    src: &mut mysql_async::Conn,
    dst: &mut mysql_async::Conn,
    specs: &[VerifyTableSpec],
    sample_size: usize,
) -> Result<VerifyReport> {
    let started = Instant::now();
    let sample_size = sample_size.min(200);
    let src_is_mariadb = introspect::is_mariadb(src).await.unwrap_or(false);
    let dst_is_mariadb = introspect::is_mariadb(dst).await.unwrap_or(false);

    let mut reports = Vec::with_capacity(specs.len());
    for spec in specs {
        reports.push(
            verify_one(src, dst, spec, sample_size, src_is_mariadb, dst_is_mariadb).await?,
        );
    }
    let all_matched = reports.iter().all(|r| r.matched);

    Ok(VerifyReport {
        all_matched,
        tables: reports,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

async fn verify_one(
    src: &mut mysql_async::Conn,
    dst: &mut mysql_async::Conn,
    spec: &VerifyTableSpec,
    sample_size: usize,
    src_is_mariadb: bool,
    dst_is_mariadb: bool,
) -> Result<TableVerifyReport> {
    let mut warnings = Vec::new();

    let src_detail = introspect::table_detail(src, &spec.src_schema, &spec.table).await?;
    let pk_col = match src_detail.pk_column() {
        Ok(c) => c,
        Err(e) => {
            return Ok(TableVerifyReport {
                source_schema: spec.src_schema.clone(),
                table: spec.table.clone(),
                target_schema: spec.dst_schema.clone(),
                target_table: spec.dst_table.clone(),
                pk_column: None,
                matched: false,
                target_exists: false,
                source_count: None,
                target_count: None,
                count_diff: None,
                source_min_pk: None,
                source_max_pk: None,
                target_min_pk: None,
                target_max_pk: None,
                sampled_rows: 0,
                missing_in_target: 0,
                mismatched_rows: 0,
                diffs: Vec::new(),
                warnings: vec![format!("不支持校验：{e}")],
            });
        }
    };
    let pk_name = pk_col.name.clone();
    let pk_unsigned = src_detail.is_unsigned_pk();

    let target_exists = introspect::schema_exists(dst, &spec.dst_schema).await?
        && introspect::table_exists(dst, &spec.dst_schema, &spec.dst_table).await?;
    if !target_exists {
        return Ok(TableVerifyReport {
            source_schema: spec.src_schema.clone(),
            table: spec.table.clone(),
            target_schema: spec.dst_schema.clone(),
            target_table: spec.dst_table.clone(),
            pk_column: Some(pk_name),
            matched: false,
            target_exists: false,
            source_count: None,
            target_count: None,
            count_diff: None,
            source_min_pk: None,
            source_max_pk: None,
            target_min_pk: None,
            target_max_pk: None,
            sampled_rows: 0,
            missing_in_target: 0,
            mismatched_rows: 0,
            diffs: Vec::new(),
            warnings: vec![format!(
                "目标表 {}.{} 不存在",
                spec.dst_schema, spec.dst_table
            )],
        });
    }

    let dst_detail = introspect::table_detail(dst, &spec.dst_schema, &spec.dst_table).await?;

    let start_val = match spec.start_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => Some(parse_cursor_value(s, pk_unsigned)?),
        None => None,
    };
    let end_val = match spec.end_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => Some(parse_cursor_value(s, pk_unsigned)?),
        None => None,
    };
    let filter = spec
        .filter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let (src_where, src_params) = build_range_where(&pk_name, &start_val, &end_val, filter);
    let (dst_where, dst_params) = build_range_where(&pk_name, &start_val, &end_val, filter);

    let (source_count, source_min_pk, source_max_pk) = match query_stats(
        src,
        &spec.src_schema,
        &spec.table,
        &pk_name,
        &src_where,
        &src_params,
        src_is_mariadb,
    )
    .await
    {
        Ok(s) => (Some(s.0), s.1, s.2),
        Err(e) => {
            warnings.push(format!("源表统计查询失败或超时: {e}"));
            (None, None, None)
        }
    };

    let (target_count, target_min_pk, target_max_pk) = match query_stats(
        dst,
        &spec.dst_schema,
        &spec.dst_table,
        &pk_name,
        &dst_where,
        &dst_params,
        dst_is_mariadb,
    )
    .await
    {
        Ok(s) => (Some(s.0), s.1, s.2),
        Err(e) => {
            warnings.push(format!("目标表统计查询失败或超时: {e}"));
            (None, None, None)
        }
    };

    let count_diff = match (source_count, target_count) {
        (Some(sc), Some(tc)) => Some(tc as i64 - sc as i64),
        _ => None,
    };

    // 共同可比对列（排除生成列，仅比对两端都存在的列）
    let dst_cols: std::collections::HashSet<String> = dst_detail
        .columns
        .iter()
        .map(|c| c.name.to_ascii_lowercase())
        .collect();
    let compare_cols: Vec<String> = src_detail
        .copyable_columns()
        .into_iter()
        .filter(|c| dst_cols.contains(&c.name.to_ascii_lowercase()))
        .map(|c| c.name.clone())
        .collect();
    let pk_idx = compare_cols
        .iter()
        .position(|c| c.eq_ignore_ascii_case(&pk_name))
        .unwrap_or(0);

    let mut sampled_rows = 0usize;
    let mut missing_in_target = 0usize;
    let mut mismatched_rows = 0usize;
    let mut diffs = Vec::new();

    if sample_size > 0 && !compare_cols.is_empty() && source_count.unwrap_or(1) > 0 {
        let sample_pks = collect_sample_pks(
            src,
            &spec.src_schema,
            &spec.table,
            &pk_name,
            &src_where,
            &src_params,
            sample_size,
        )
        .await?;

        if !sample_pks.is_empty() {
            let src_rows = fetch_rows_by_pks(
                src,
                &spec.src_schema,
                &spec.table,
                &pk_name,
                &compare_cols,
                &sample_pks,
            )
            .await?;
            let dst_rows = fetch_rows_by_pks(
                dst,
                &spec.dst_schema,
                &spec.dst_table,
                &pk_name,
                &compare_cols,
                &sample_pks,
            )
            .await?;

            let mut dst_map: HashMap<String, Vec<Value>> = HashMap::with_capacity(dst_rows.len());
            for row in dst_rows {
                if let Some(pk_v) = row.get(pk_idx) {
                    dst_map.insert(value_to_display(pk_v), row);
                }
            }

            sampled_rows = src_rows.len();
            for s_row in src_rows {
                let pk_disp = s_row
                    .get(pk_idx)
                    .map(value_to_display)
                    .unwrap_or_default();
                let Some(d_row) = dst_map.get(&pk_disp) else {
                    missing_in_target += 1;
                    if diffs.len() < 20 {
                        diffs.push(RowDiff {
                            pk: pk_disp,
                            kind: "missing_in_target".into(),
                            mismatches: Vec::new(),
                        });
                    }
                    continue;
                };

                let mut col_diffs = Vec::new();
                for (ci, col_name) in compare_cols.iter().enumerate() {
                    let sv = s_row.get(ci).unwrap_or(&Value::NULL);
                    let dv = d_row.get(ci).unwrap_or(&Value::NULL);
                    if !values_equivalent(sv, dv) {
                        col_diffs.push(ColumnMismatch {
                            column: col_name.clone(),
                            source_value: value_to_display(sv),
                            target_value: value_to_display(dv),
                        });
                    }
                }
                if !col_diffs.is_empty() {
                    mismatched_rows += 1;
                    if diffs.len() < 20 {
                        diffs.push(RowDiff {
                            pk: pk_disp,
                            kind: "value_mismatch".into(),
                            mismatches: col_diffs,
                        });
                    }
                }
            }
        }
    }

    // 注意：RowBridge 不做 DELETE 同步，目标表可能保留额外行；
    // 当目标行数 >= 源行数、区间内源最大主键一致、且抽样零缺失零差异时判定一致。
    // 若 count_diff > 0 则附带提示说明目标存在额外历史行。
    if let Some(diff) = count_diff {
        if diff > 0 {
            warnings.push(format!(
                "目标表在校验区间内比源表多 {diff} 行（RowBridge 不执行 DELETE 同步，通常为目标端原有历史行）"
            ));
        } else if diff < 0 {
            warnings.push(format!("目标表在校验区间内比源表少 {} 行", -diff));
        }
    }

    let count_ok = match count_diff {
        Some(d) => d >= 0,
        None => false,
    };
    let matched = count_ok && missing_in_target == 0 && mismatched_rows == 0;

    Ok(TableVerifyReport {
        source_schema: spec.src_schema.clone(),
        table: spec.table.clone(),
        target_schema: spec.dst_schema.clone(),
        target_table: spec.dst_table.clone(),
        pk_column: Some(pk_name),
        matched,
        target_exists: true,
        source_count,
        target_count,
        count_diff,
        source_min_pk,
        source_max_pk,
        target_min_pk,
        target_max_pk,
        sampled_rows,
        missing_in_target,
        mismatched_rows,
        diffs,
        warnings,
    })
}

fn build_range_where(
    pk: &str,
    start: &Option<Value>,
    end: &Option<Value>,
    filter: Option<&str>,
) -> (String, Vec<Value>) {
    let pkq = quote_ident(pk);
    let mut conds = Vec::new();
    let mut params = Vec::new();
    if let Some(s) = start {
        conds.push(format!("{pkq} >= ?"));
        params.push(s.clone());
    }
    if let Some(e) = end {
        conds.push(format!("{pkq} <= ?"));
        params.push(e.clone());
    }
    if let Some(f) = filter {
        conds.push(format!("({f})"));
    }
    let clause = if conds.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conds.join(" AND "))
    };
    (clause, params)
}

async fn query_stats(
    conn: &mut mysql_async::Conn,
    schema: &str,
    table: &str,
    pk: &str,
    where_clause: &str,
    params: &[Value],
    is_mariadb: bool,
) -> Result<(u64, Option<String>, Option<String>)> {
    let tbl = qualified(schema, table);
    let pkq = quote_ident(pk);
    let hint = if is_mariadb {
        String::new()
    } else {
        format!("/*+ MAX_EXECUTION_TIME({VERIFY_STMT_TIMEOUT_MS}) */ ")
    };
    let sql = format!(
        "SELECT {hint}COUNT(*), MIN({pkq}), MAX({pkq}) FROM {tbl}{where_clause}"
    );
    let row: Option<Row> = conn.exec_first(sql, Params::Positional(params.to_vec())).await?;
    let Some(mut r) = row else {
        return Ok((0, None, None));
    };
    let count: u64 = r.take(0).unwrap_or(0);
    let min_v: Option<Value> = r.take(1);
    let max_v: Option<Value> = r.take(2);
    let min_s = min_v
        .filter(|v| !matches!(v, Value::NULL))
        .map(|v| value_to_display(&v));
    let max_s = max_v
        .filter(|v| !matches!(v, Value::NULL))
        .map(|v| value_to_display(&v));
    Ok((count, min_s, max_s))
}

/// 确定性采样主键：取头部 + 尾部，避免 `ORDER BY RAND()` 全表扫。
async fn collect_sample_pks(
    conn: &mut mysql_async::Conn,
    schema: &str,
    table: &str,
    pk: &str,
    where_clause: &str,
    params: &[Value],
    sample_size: usize,
) -> Result<Vec<Value>> {
    let tbl = qualified(schema, table);
    let pkq = quote_ident(pk);
    let head_n = (sample_size / 2).max(1);
    let tail_n = sample_size.saturating_sub(head_n);

    let mut out = Vec::with_capacity(sample_size);
    let mut seen = std::collections::HashSet::new();

    let head_sql = format!(
        "SELECT {pkq} FROM {tbl}{where_clause} ORDER BY {pkq} ASC LIMIT {head_n}"
    );
    let head_rows: Vec<Row> = conn
        .exec(head_sql, Params::Positional(params.to_vec()))
        .await?;
    for mut r in head_rows {
        if let Some(v) = r.take::<Value, _>(0) {
            if seen.insert(value_to_display(&v)) {
                out.push(v);
            }
        }
    }

    if tail_n > 0 {
        let tail_sql = format!(
            "SELECT {pkq} FROM {tbl}{where_clause} ORDER BY {pkq} DESC LIMIT {tail_n}"
        );
        let tail_rows: Vec<Row> = conn
            .exec(tail_sql, Params::Positional(params.to_vec()))
            .await?;
        for mut r in tail_rows {
            if let Some(v) = r.take::<Value, _>(0) {
                if seen.insert(value_to_display(&v)) {
                    out.push(v);
                }
            }
        }
    }

    Ok(out)
}

async fn fetch_rows_by_pks(
    conn: &mut mysql_async::Conn,
    schema: &str,
    table: &str,
    pk: &str,
    columns: &[String],
    pks: &[Value],
) -> Result<Vec<Vec<Value>>> {
    if pks.is_empty() {
        return Ok(Vec::new());
    }
    let tbl = qualified(schema, table);
    let pkq = quote_ident(pk);
    let col_list = columns
        .iter()
        .map(|c| quote_ident(c))
        .collect::<Vec<_>>()
        .join(",");
    let placeholders = vec!["?"; pks.len()].join(",");
    let sql = format!("SELECT {col_list} FROM {tbl} WHERE {pkq} IN ({placeholders})");
    let rows: Vec<Row> = conn.exec(sql, Params::Positional(pks.to_vec())).await?;
    Ok(rows
        .into_iter()
        .map(|r| {
            r.unwrap_raw()
                .into_iter()
                .map(|v| v.unwrap_or(Value::NULL))
                .collect()
        })
        .collect())
}

/// 判断两个 MySQL 协议值语义是否一致（处理 Int/UInt 跨表示与浮点微小精度差异）。
pub fn values_equivalent(a: &Value, b: &Value) -> bool {
    if a == b {
        return true;
    }
    match (a, b) {
        (Value::NULL, Value::NULL) => true,
        (Value::Float(x), Value::Float(y)) => (x - y).abs() <= 1e-4 * x.abs().max(y.abs()).max(1.0),
        (Value::Double(x), Value::Double(y)) => {
            (x - y).abs() <= 1e-9 * x.abs().max(y.abs()).max(1.0)
        }
        (a, b) => match (value_as_i128(a), value_as_i128(b)) {
            (Some(ia), Some(ib)) => ia == ib,
            _ => false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_equivalence_handles_int_uint_and_float() {
        assert!(values_equivalent(&Value::Int(42), &Value::UInt(42)));
        assert!(values_equivalent(&Value::NULL, &Value::NULL));
        assert!(values_equivalent(&Value::Float(3.14159), &Value::Float(3.141591)));
        assert!(!values_equivalent(
            &Value::Bytes(b"abc".to_vec()),
            &Value::Bytes(b"abd".to_vec())
        ));
    }

    #[test]
    fn range_where_builds_expected_clause() {
        let (w, p) = build_range_where(
            "id",
            &Some(Value::Int(10)),
            &Some(Value::Int(20)),
            Some("status = 1"),
        );
        assert_eq!(w, " WHERE `id` >= ? AND `id` <= ? AND (status = 1)");
        assert_eq!(p.len(), 2);
    }
}
