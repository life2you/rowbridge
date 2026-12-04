//! 源库与目标库的表结构深度对比（只读）。
//!
//! 对比维度：
//! - 表存在性（目标缺表 / 目标多出的表 / 源表不存在）
//! - 列差异（缺列、多列、类型变化、长度收窄、可空性变化、默认值变化、Extra 变化、Collation 变化）
//! - 索引差异（缺索引、多索引、唯一性或列顺序变化）
//! - 触发器差异
//! - 对目标缺表/缺列自动给出适配目标 MySQL 版本的建议 DDL（复用 `ddl::rewrite_create_table` 与 `preflight::build_add_column_ddl`）
//!
//! 为适配 MySQL 8.0 ↔ 5.7 跨版本对比，内部做了低噪声归一化：
//! - 忽略 MySQL 8.0 省略整型显示宽度带来的伪差异（如 `int` vs `int(11)`、`bigint` vs `bigint(20)`，保留 `tinyint(1)` 语义区分）
//! - 忽略 MySQL 8.0 在时间戳列上附加的 `DEFAULT_GENERATED` 标记

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::ddl::{rewrite_create_table, RewriteOptions, RewriteResult};
use crate::introspect::{self, ColumnInfo, IndexInfo, TableDetail};
use crate::preflight::build_add_column_ddl;
use crate::Result;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffTableSpec {
    pub src_schema: String,
    pub table: String,
    pub dst_schema: String,
    pub dst_table: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffOptions {
    /// 忽略列级 collation 差异（如 8.0 utf8mb4_0900_ai_ci 与 5.7 utf8mb4_general_ci）
    #[serde(default)]
    pub ignore_collation: bool,
    /// 整库对比时是否列出目标库多出的表（单表指定模式默认不扫描目标全库）
    #[serde(default = "default_true")]
    pub include_extra_tables: bool,
    /// 目标缺失表时是否生成改写后的建议 CREATE TABLE DDL
    #[serde(default = "default_true")]
    pub include_ddl: bool,
}

impl Default for DiffOptions {
    fn default() -> Self {
        Self {
            ignore_collation: false,
            include_extra_tables: true,
            include_ddl: true,
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnBrief {
    pub name: String,
    pub column_type: String,
    pub is_nullable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub extra: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collation: Option<String>,
}

impl From<&ColumnInfo> for ColumnBrief {
    fn from(c: &ColumnInfo) -> Self {
        Self {
            name: c.name.clone(),
            column_type: c.column_type.clone(),
            is_nullable: c.is_nullable,
            default: c.column_default.clone(),
            extra: c.extra.clone(),
            collation: c.collation.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnDiff {
    pub column: String,
    /// 产生差异的维度：`type` | `nullable` | `default` | `extra` | `collation`
    pub changed_fields: Vec<String>,
    pub source: ColumnBrief,
    pub target: ColumnBrief,
    /// 高风险标记：`narrowed`（目标列长度小于源列）/ `type_changed`（基础类型变化）/ `not_null_tightened`（源可空目标非空）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub risk: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexSummary {
    pub name: String,
    pub unique: bool,
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexDiff {
    pub name: String,
    pub source: IndexSummary,
    pub target: IndexSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableSchemaDiff {
    pub source_schema: String,
    pub table: String,
    pub target_schema: String,
    pub target_table: String,
    /// `identical` | `different` | `missing_in_target` | `missing_in_source`
    pub status: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_columns: Vec<ColumnBrief>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_columns: Vec<ColumnBrief>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_columns: Vec<ColumnDiff>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_indexes: Vec<IndexSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_indexes: Vec<IndexSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_indexes: Vec<IndexDiff>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_triggers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_triggers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_create_ddl: Option<RewriteResult>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub suggested_alter_sqls: Vec<String>,
}

impl TableSchemaDiff {
    pub fn diff_count(&self) -> usize {
        self.missing_columns.len()
            + self.extra_columns.len()
            + self.changed_columns.len()
            + self.missing_indexes.len()
            + self.extra_indexes.len()
            + self.changed_indexes.len()
            + self.missing_triggers.len()
            + self.extra_triggers.len()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchemaDiffReport {
    pub source_version: String,
    pub target_version: String,
    pub source_schema: String,
    pub target_schema: String,
    pub all_identical: bool,
    pub identical_count: usize,
    pub different_count: usize,
    pub missing_in_target_count: usize,
    pub missing_in_source_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_target_tables: Vec<String>,
    pub tables: Vec<TableSchemaDiff>,
    pub elapsed_ms: u64,
}

/// 对比指定表或整个数据库的表结构差异（纯只读）。
pub async fn diff_schema(
    src: &mut mysql_async::Conn,
    dst: &mut mysql_async::Conn,
    src_schema: &str,
    dst_schema: &str,
    explicit_tables: Option<&[DiffTableSpec]>,
    opts: &DiffOptions,
) -> Result<SchemaDiffReport> {
    let started = Instant::now();
    let src_ver = introspect::server_version(src).await?;
    let dst_ver = introspect::server_version(dst).await?;
    let dst_is_mariadb = introspect::is_mariadb(dst).await.unwrap_or(false);

    let dst_schema_exists = introspect::schema_exists(dst, dst_schema).await?;
    let dst_base_tables: HashSet<String> = if dst_schema_exists {
        introspect::list_tables(dst, dst_schema)
            .await?
            .into_iter()
            .filter(|t| {
                !t.table_type
                    .as_deref()
                    .map(|ty| ty.eq_ignore_ascii_case("VIEW"))
                    .unwrap_or(false)
            })
            .map(|t| t.name)
            .collect()
    } else {
        HashSet::new()
    };

    let (specs, extra_target_tables) = match explicit_tables {
        Some(list) if !list.is_empty() => (list.to_vec(), Vec::new()),
        _ => {
            let src_tables: Vec<String> = introspect::list_tables(src, src_schema)
                .await?
                .into_iter()
                .filter(|t| {
                    !t.table_type
                        .as_deref()
                        .map(|ty| ty.eq_ignore_ascii_case("VIEW"))
                        .unwrap_or(false)
                })
                .map(|t| t.name)
                .collect();
            let src_set: HashSet<&str> = src_tables.iter().map(String::as_str).collect();
            let mut extra = if opts.include_extra_tables {
                dst_base_tables
                    .iter()
                    .filter(|t| !src_set.contains(t.as_str()))
                    .cloned()
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            extra.sort();

            let specs = src_tables
                .into_iter()
                .map(|t| DiffTableSpec {
                    src_schema: src_schema.to_string(),
                    dst_schema: dst_schema.to_string(),
                    dst_table: t.clone(),
                    table: t,
                })
                .collect();
            (specs, extra)
        }
    };

    let mut diffs = Vec::with_capacity(specs.len());
    for spec in &specs {
        let src_exists = introspect::table_exists(src, &spec.src_schema, &spec.table).await?;
        let dst_exists = if dst_schema_exists {
            introspect::table_exists(dst, &spec.dst_schema, &spec.dst_table).await?
        } else {
            false
        };

        if !src_exists {
            diffs.push(TableSchemaDiff {
                source_schema: spec.src_schema.clone(),
                table: spec.table.clone(),
                target_schema: spec.dst_schema.clone(),
                target_table: spec.dst_table.clone(),
                status: "missing_in_source".into(),
                missing_columns: Vec::new(),
                extra_columns: Vec::new(),
                changed_columns: Vec::new(),
                missing_indexes: Vec::new(),
                extra_indexes: Vec::new(),
                changed_indexes: Vec::new(),
                missing_triggers: Vec::new(),
                extra_triggers: Vec::new(),
                suggested_create_ddl: None,
                suggested_alter_sqls: Vec::new(),
            });
            continue;
        }

        let src_detail = introspect::table_detail(src, &spec.src_schema, &spec.table).await?;

        if !dst_exists {
            let suggested_create_ddl = if opts.include_ddl {
                match introspect::show_create_table(src, &spec.src_schema, &spec.table).await {
                    Ok(raw) => Some(rewrite_create_table(
                        &raw,
                        &RewriteOptions {
                            dst_schema: spec.dst_schema.clone(),
                            dst_table: spec.dst_table.clone(),
                            strip_auto_increment: true,
                            strip_foreign_keys: true,
                            map_collation: true,
                            compat_57_ddl: true,
                            target_version: dst_ver,
                            target_is_mariadb: dst_is_mariadb,
                        },
                    )),
                    Err(_) => None,
                }
            } else {
                None
            };
            diffs.push(TableSchemaDiff {
                source_schema: spec.src_schema.clone(),
                table: spec.table.clone(),
                target_schema: spec.dst_schema.clone(),
                target_table: spec.dst_table.clone(),
                status: "missing_in_target".into(),
                missing_columns: src_detail.columns.iter().map(ColumnBrief::from).collect(),
                extra_columns: Vec::new(),
                changed_columns: Vec::new(),
                missing_indexes: group_indexes(&src_detail.indexes).into_values().collect(),
                extra_indexes: Vec::new(),
                changed_indexes: Vec::new(),
                missing_triggers: src_detail.triggers.clone(),
                extra_triggers: Vec::new(),
                suggested_create_ddl,
                suggested_alter_sqls: Vec::new(),
            });
            continue;
        }

        let dst_detail = introspect::table_detail(dst, &spec.dst_schema, &spec.dst_table).await?;
        diffs.push(diff_table_details(&src_detail, &dst_detail, dst_ver, opts));
    }

    let identical_count = diffs.iter().filter(|d| d.status == "identical").count();
    let different_count = diffs.iter().filter(|d| d.status == "different").count();
    let missing_in_target_count = diffs
        .iter()
        .filter(|d| d.status == "missing_in_target")
        .count();
    let missing_in_source_count = diffs
        .iter()
        .filter(|d| d.status == "missing_in_source")
        .count();
    let all_identical = different_count == 0
        && missing_in_target_count == 0
        && missing_in_source_count == 0
        && extra_target_tables.is_empty();

    Ok(SchemaDiffReport {
        source_version: format!("{}.{}.{}", src_ver.0, src_ver.1, src_ver.2),
        target_version: format!("{}.{}.{}", dst_ver.0, dst_ver.1, dst_ver.2),
        source_schema: src_schema.to_string(),
        target_schema: dst_schema.to_string(),
        all_identical,
        identical_count,
        different_count,
        missing_in_target_count,
        missing_in_source_count,
        extra_target_tables,
        tables: diffs,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

/// 纯内存结构对比：给定源/目标两份 `TableDetail`，输出列、索引、触发器差异及补列 DDL。
pub fn diff_table_details(
    src: &TableDetail,
    dst: &TableDetail,
    target_version: (u16, u16, u16),
    opts: &DiffOptions,
) -> TableSchemaDiff {
    let dst_col_map: HashMap<&str, &ColumnInfo> =
        dst.columns.iter().map(|c| (c.name.as_str(), c)).collect();
    let src_col_set: HashSet<&str> = src.columns.iter().map(|c| c.name.as_str()).collect();

    let mut missing_columns = Vec::new();
    let mut changed_columns = Vec::new();
    let mut suggested_alter_sqls = Vec::new();

    for (idx, sc) in src.columns.iter().enumerate() {
        match dst_col_map.get(sc.name.as_str()) {
            None => {
                missing_columns.push(ColumnBrief::from(sc));
                if opts.include_ddl {
                    let after_col = if idx > 0 {
                        src.columns[..idx]
                            .iter()
                            .rev()
                            .find(|c| dst_col_map.contains_key(c.name.as_str()))
                            .map(|c| c.name.as_str())
                    } else {
                        None
                    };
                    suggested_alter_sqls.push(build_add_column_ddl(
                        &dst.schema,
                        &dst.table,
                        sc,
                        after_col,
                        target_version,
                    ));
                }
            }
            Some(dc) => {
                if let Some(cd) = compare_column(sc, dc, opts.ignore_collation) {
                    changed_columns.push(cd);
                }
            }
        }
    }

    let extra_columns: Vec<ColumnBrief> = dst
        .columns
        .iter()
        .filter(|dc| !src_col_set.contains(dc.name.as_str()))
        .map(ColumnBrief::from)
        .collect();

    // 索引对比
    let src_idx = group_indexes(&src.indexes);
    let dst_idx = group_indexes(&dst.indexes);

    let mut missing_indexes = Vec::new();
    let mut changed_indexes = Vec::new();
    for (name, si) in &src_idx {
        match dst_idx.get(name) {
            None => missing_indexes.push(si.clone()),
            Some(di) if si != di => {
                changed_indexes.push(IndexDiff {
                    name: name.clone(),
                    source: si.clone(),
                    target: di.clone(),
                });
            }
            _ => {}
        }
    }
    let extra_indexes: Vec<IndexSummary> = dst_idx
        .iter()
        .filter(|(name, _)| !src_idx.contains_key(*name))
        .map(|(_, di)| di.clone())
        .collect();

    // 触发器对比
    let src_trg: HashSet<&str> = src.triggers.iter().map(String::as_str).collect();
    let dst_trg: HashSet<&str> = dst.triggers.iter().map(String::as_str).collect();
    let mut missing_triggers: Vec<String> = src
        .triggers
        .iter()
        .filter(|t| !dst_trg.contains(t.as_str()))
        .cloned()
        .collect();
    missing_triggers.sort();
    let mut extra_triggers: Vec<String> = dst
        .triggers
        .iter()
        .filter(|t| !src_trg.contains(t.as_str()))
        .cloned()
        .collect();
    extra_triggers.sort();

    let has_diff = !missing_columns.is_empty()
        || !extra_columns.is_empty()
        || !changed_columns.is_empty()
        || !missing_indexes.is_empty()
        || !extra_indexes.is_empty()
        || !changed_indexes.is_empty()
        || !missing_triggers.is_empty()
        || !extra_triggers.is_empty();

    TableSchemaDiff {
        source_schema: src.schema.clone(),
        table: src.table.clone(),
        target_schema: dst.schema.clone(),
        target_table: dst.table.clone(),
        status: if has_diff {
            "different".into()
        } else {
            "identical".into()
        },
        missing_columns,
        extra_columns,
        changed_columns,
        missing_indexes,
        extra_indexes,
        changed_indexes,
        missing_triggers,
        extra_triggers,
        suggested_create_ddl: None,
        suggested_alter_sqls,
    }
}

fn group_indexes(indexes: &[IndexInfo]) -> BTreeMap<String, IndexSummary> {
    let mut raw: BTreeMap<String, (bool, Vec<(u32, String)>)> = BTreeMap::new();
    for idx in indexes {
        let entry = raw
            .entry(idx.name.clone())
            .or_insert_with(|| (!idx.non_unique, Vec::new()));
        entry.1.push((idx.seq, idx.column.clone()));
    }
    raw.into_iter()
        .map(|(name, (unique, mut cols))| {
            cols.sort_by_key(|(seq, _)| *seq);
            (
                name.clone(),
                IndexSummary {
                    name,
                    unique,
                    columns: cols.into_iter().map(|(_, c)| c).collect(),
                },
            )
        })
        .collect()
}

fn compare_column(
    sc: &ColumnInfo,
    dc: &ColumnInfo,
    ignore_collation: bool,
) -> Option<ColumnDiff> {
    let mut changed_fields = Vec::new();
    let mut risk: Option<String> = None;

    let s_norm_ty = normalize_column_type(&sc.column_type);
    let d_norm_ty = normalize_column_type(&dc.column_type);
    if s_norm_ty != d_norm_ty {
        changed_fields.push("type".to_string());
        risk = classify_type_risk(&s_norm_ty, &d_norm_ty);
    }

    if sc.is_nullable != dc.is_nullable {
        changed_fields.push("nullable".to_string());
        if sc.is_nullable && !dc.is_nullable && risk.is_none() {
            risk = Some("not_null_tightened".to_string());
        }
    }

    if normalize_default(sc.column_default.as_deref())
        != normalize_default(dc.column_default.as_deref())
    {
        changed_fields.push("default".to_string());
    }

    if normalize_extra(&sc.extra) != normalize_extra(&dc.extra) {
        changed_fields.push("extra".to_string());
    }

    if !ignore_collation && sc.collation != dc.collation {
        changed_fields.push("collation".to_string());
    }

    if changed_fields.is_empty() {
        return None;
    }

    Some(ColumnDiff {
        column: sc.name.clone(),
        changed_fields,
        source: ColumnBrief::from(sc),
        target: ColumnBrief::from(dc),
        risk,
    })
}

/// 归一化列类型以消除 MySQL 8.0 去掉整型显示宽度导致的伪差异。
/// 例：`int(11)` → `int`、`bigint(20) unsigned` → `bigint unsigned`，保留 `tinyint(1)`。
fn normalize_column_type(raw: &str) -> String {
    let lower = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let mut parts = lower.split_whitespace();
    let Some(first) = parts.next() else {
        return lower;
    };
    let rest: Vec<&str> = parts.collect();

    let normalized_first = if let Some(paren) = first.find('(') {
        let base = &first[..paren];
        let is_int = matches!(base, "tinyint" | "smallint" | "mediumint" | "int" | "bigint");
        let is_bool_tinyint = first == "tinyint(1)";
        if is_int && !is_bool_tinyint {
            base
        } else {
            first
        }
    } else {
        first
    };

    if rest.is_empty() {
        normalized_first.to_string()
    } else {
        format!("{normalized_first} {}", rest.join(" "))
    }
}

fn normalize_default(def: Option<&str>) -> Option<String> {
    let raw = def?.trim();
    let upper = raw.to_ascii_uppercase();
    if upper == "NULL" {
        return None;
    }
    if upper == "CURRENT_TIMESTAMP()" || upper == "CURRENT_TIMESTAMP" {
        return Some("CURRENT_TIMESTAMP".to_string());
    }
    Some(raw.to_string())
}

/// 归一化 `EXTRA` 字段：忽略 MySQL 8.0 自动附加的 `DEFAULT_GENERATED` 标记。
fn normalize_extra(extra: &str) -> String {
    extra
        .to_ascii_lowercase()
        .split_whitespace()
        .filter(|tok| *tok != "default_generated")
        .collect::<Vec<_>>()
        .join(" ")
}

fn classify_type_risk(s_ty: &str, d_ty: &str) -> Option<String> {
    let (s_base, s_len) = split_type(s_ty);
    let (d_base, d_len) = split_type(d_ty);
    if s_base != d_base {
        Some("type_changed".to_string())
    } else if let (Some(sl), Some(dl)) = (s_len, d_len) {
        if sl > dl {
            Some("narrowed".to_string())
        } else {
            None
        }
    } else {
        None
    }
}

fn split_type(ty: &str) -> (String, Option<u64>) {
    let head = ty.split_whitespace().next().unwrap_or(ty);
    match head.find('(') {
        Some(i) => {
            let base = head[..i].to_string();
            let num = head[i + 1..]
                .split(')')
                .next()
                .and_then(|s| s.split(',').next())
                .and_then(|s| s.trim().parse::<u64>().ok());
            (base, num)
        }
        None => (head.to_string(), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(name: &str, ty: &str, nullable: bool, default: Option<&str>, extra: &str) -> ColumnInfo {
        ColumnInfo {
            name: name.into(),
            data_type: split_type(ty).0,
            column_type: ty.into(),
            is_nullable: nullable,
            column_default: default.map(String::from),
            extra: extra.into(),
            charset: None,
            collation: None,
            is_primary: name == "id",
        }
    }

    #[test]
    fn normalizes_mysql8_vs_57_display_width_and_default_generated() {
        let src = TableDetail {
            schema: "db_a".into(),
            table: "orders".into(),
            columns: vec![
                col("id", "bigint unsigned", false, None, "auto_increment"),
                col("status", "int", false, Some("0"), ""),
                col(
                    "updated_at",
                    "timestamp",
                    false,
                    Some("CURRENT_TIMESTAMP"),
                    "DEFAULT_GENERATED on update CURRENT_TIMESTAMP",
                ),
            ],
            indexes: vec![IndexInfo {
                name: "PRIMARY".into(),
                column: "id".into(),
                seq: 1,
                non_unique: false,
            }],
            primary_key: vec!["id".into()],
            triggers: Vec::new(),
        };

        let dst = TableDetail {
            schema: "db_b".into(),
            table: "orders".into(),
            columns: vec![
                col("id", "bigint(20) unsigned", false, None, "auto_increment"),
                col("status", "int(11)", false, Some("0"), ""),
                col(
                    "updated_at",
                    "timestamp",
                    false,
                    Some("CURRENT_TIMESTAMP"),
                    "on update CURRENT_TIMESTAMP",
                ),
            ],
            indexes: vec![IndexInfo {
                name: "PRIMARY".into(),
                column: "id".into(),
                seq: 1,
                non_unique: false,
            }],
            primary_key: vec!["id".into()],
            triggers: Vec::new(),
        };

        let diff = diff_table_details(&src, &dst, (5, 7, 44), &DiffOptions::default());
        assert_eq!(diff.status, "identical");
        assert_eq!(diff.diff_count(), 0);
    }

    #[test]
    fn detects_missing_extra_changed_columns_and_indexes() {
        let mut s_name = col("name", "varchar(128)", true, None, "");
        s_name.collation = Some("utf8mb4_0900_ai_ci".into());
        let mut d_name = col("name", "varchar(64)", false, Some("''"), "");
        d_name.collation = Some("utf8mb4_general_ci".into());

        let src = TableDetail {
            schema: "db_a".into(),
            table: "users".into(),
            columns: vec![
                col("id", "bigint", false, None, "auto_increment"),
                s_name,
                col("email", "varchar(128)", true, None, ""),
            ],
            indexes: vec![
                IndexInfo {
                    name: "PRIMARY".into(),
                    column: "id".into(),
                    seq: 1,
                    non_unique: false,
                },
                IndexInfo {
                    name: "idx_email".into(),
                    column: "email".into(),
                    seq: 1,
                    non_unique: false,
                },
                IndexInfo {
                    name: "idx_combo".into(),
                    column: "name".into(),
                    seq: 1,
                    non_unique: true,
                },
                IndexInfo {
                    name: "idx_combo".into(),
                    column: "email".into(),
                    seq: 2,
                    non_unique: true,
                },
            ],
            primary_key: vec!["id".into()],
            triggers: vec!["trg_src_only".into()],
        };

        let dst = TableDetail {
            schema: "db_b".into(),
            table: "users".into(),
            columns: vec![
                col("id", "bigint(20)", false, None, "auto_increment"),
                d_name,
                col("legacy_flag", "tinyint(1)", true, Some("0"), ""),
            ],
            indexes: vec![
                IndexInfo {
                    name: "PRIMARY".into(),
                    column: "id".into(),
                    seq: 1,
                    non_unique: false,
                },
                IndexInfo {
                    name: "idx_combo".into(),
                    column: "name".into(),
                    seq: 1,
                    non_unique: true,
                },
                IndexInfo {
                    name: "idx_legacy".into(),
                    column: "legacy_flag".into(),
                    seq: 1,
                    non_unique: true,
                },
            ],
            primary_key: vec!["id".into()],
            triggers: vec!["trg_dst_only".into()],
        };

        let diff = diff_table_details(&src, &dst, (5, 7, 44), &DiffOptions::default());
        assert_eq!(diff.status, "different");
        assert_eq!(diff.missing_columns.len(), 1);
        assert_eq!(diff.missing_columns[0].name, "email");
        assert_eq!(diff.suggested_alter_sqls.len(), 1);
        assert!(diff.suggested_alter_sqls[0].contains("ADD COLUMN `email`"));
        assert_eq!(diff.extra_columns.len(), 1);
        assert_eq!(diff.extra_columns[0].name, "legacy_flag");

        assert_eq!(diff.changed_columns.len(), 1);
        let cd = &diff.changed_columns[0];
        assert_eq!(cd.column, "name");
        assert_eq!(cd.risk.as_deref(), Some("narrowed"));
        assert!(cd.changed_fields.contains(&"type".to_string()));
        assert!(cd.changed_fields.contains(&"nullable".to_string()));
        assert!(cd.changed_fields.contains(&"default".to_string()));
        assert!(cd.changed_fields.contains(&"collation".to_string()));

        assert_eq!(diff.missing_indexes.len(), 1);
        assert_eq!(diff.missing_indexes[0].name, "idx_email");
        assert!(diff.missing_indexes[0].unique);
        assert_eq!(diff.extra_indexes.len(), 1);
        assert_eq!(diff.extra_indexes[0].name, "idx_legacy");
        assert_eq!(diff.changed_indexes.len(), 1);
        assert_eq!(diff.changed_indexes[0].name, "idx_combo");
        assert_eq!(diff.missing_triggers, vec!["trg_src_only"]);
        assert_eq!(diff.extra_triggers, vec!["trg_dst_only"]);

        // 开启 ignore_collation 后 collation 不再出现在 changed_fields 中
        let diff_no_coll = diff_table_details(
            &src,
            &dst,
            (5, 7, 44),
            &DiffOptions {
                ignore_collation: true,
                ..Default::default()
            },
        );
        assert!(!diff_no_coll.changed_columns[0]
            .changed_fields
            .contains(&"collation".to_string()));
    }
}
