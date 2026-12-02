//! `SHOW CREATE TABLE` 改写流水线。
//!
//! 目标表不存在时，我们复制源表结构。但源表 DDL **不能原样执行**：
//!
//! | 问题 | 原样执行的后果 |
//! |------|----------------|
//! | 带着 `AUTO_INCREMENT=12345` | 目标表从源表当前值起跳，主键出现大段空洞 |
//! | 带着外键约束 | 被引用表可能还没建，直接报 1215/1824 |
//! | 8.0 的 `utf8mb4_0900_ai_ci` | 目标端 5.7 / MariaDB 直接建表失败 |
//! | 8.0 独有的 `CHECK`、函数索引、`INVISIBLE` | 低版本语法错误 |
//!
//! 每一步都可单独开关，改写结果以 diff 形式展示给用户确认。

use serde::{Deserialize, Serialize};

use crate::value::quote_ident;

/// 改写选项。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RewriteOptions {
    /// 目标 schema
    pub dst_schema: String,
    /// 目标表名
    pub dst_table: String,
    /// 移除 AUTO_INCREMENT=
    pub strip_auto_increment: bool,
    /// 移除外键约束
    pub strip_foreign_keys: bool,
    /// collation 降级映射
    pub map_collation: bool,
    /// 目标为 MySQL 5.7（< 8.0）时自动移除 8.0 独有不兼容语法（INVISIBLE、CHECK、ENCRYPTION 条件注释）
    #[serde(default = "default_true")]
    pub compat_57_ddl: bool,
    /// 目标服务端主版本号，用于判断是否需要降级
    pub target_version: (u16, u16, u16),
    /// 目标是否为 MariaDB
    pub target_is_mariadb: bool,
}

fn default_true() -> bool {
    true
}

/// 改写结果，包括最终 DDL 和每一步做过的改动（给 UI 展示）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RewriteResult {
    pub ddl: String,
    pub changes: Vec<RewriteChange>,
    /// 无法自动解决、需要用户决策的问题
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RewriteChange {
    pub kind: String,
    pub detail: String,
}

/// 执行改写流水线。
pub fn rewrite_create_table(original: &str, opts: &RewriteOptions) -> RewriteResult {
    let mut changes = Vec::new();
    let mut warnings = Vec::new();

    let mut ddl = original.trim().to_string();

    // 1. 表名替换：定位第一行的 CREATE TABLE `x` ( 并换成目标限定名。
    ddl = replace_table_name(&ddl, &opts.dst_schema, &opts.dst_table);
    changes.push(RewriteChange {
        kind: "table_name".into(),
        detail: format!("表名 → {}.{}", opts.dst_schema, opts.dst_table),
    });

    // 2. AUTO_INCREMENT=
    if opts.strip_auto_increment {
        if let Some(new_ddl) = strip_auto_increment_option(&ddl) {
            changes.push(RewriteChange {
                kind: "auto_increment".into(),
                detail: "移除表级 AUTO_INCREMENT 起始值（主键值由数据显式写入）".into(),
            });
            ddl = new_ddl;
        }
    }

    // 3. 外键约束
    if opts.strip_foreign_keys {
        let (new_ddl, removed) = strip_foreign_keys(&ddl);
        if !removed.is_empty() {
            changes.push(RewriteChange {
                kind: "foreign_keys".into(),
                detail: format!("移除 {} 个外键约束: {}", removed.len(), removed.join(", ")),
            });
            ddl = new_ddl;
        }
    }

    // 4. collation 降级
    if opts.map_collation {
        let (new_ddl, mapped) = map_collations(&ddl, opts.target_version, opts.target_is_mariadb);
        if !mapped.is_empty() {
            changes.push(RewriteChange {
                kind: "collation".into(),
                detail: format!("collation 降级: {}", mapped.join(", ")),
            });
            ddl = new_ddl;
        }
    }

    // 5. MySQL 8.0 → 5.7 兼容改写（移除 INVISIBLE 列属性、CHECK 约束、8.0 条件注释等）
    let target_major_minor = (opts.target_version.0, opts.target_version.1);
    let is_mysql_below_8 = !opts.target_is_mariadb && target_major_minor < (8, 0);
    if is_mysql_below_8 && opts.compat_57_ddl {
        let (new_ddl, removed_invisible) = strip_invisible_columns(&ddl);
        if removed_invisible > 0 {
            changes.push(RewriteChange {
                kind: "compat_57".into(),
                detail: format!("移除 {removed_invisible} 处 MySQL 8.0 INVISIBLE 列属性"),
            });
            ddl = new_ddl;
        }
        let (new_ddl, removed_checks) = strip_check_constraints(&ddl);
        if !removed_checks.is_empty() {
            changes.push(RewriteChange {
                kind: "compat_57".into(),
                detail: format!(
                    "移除 {} 个 MySQL 5.7 不支持的 CHECK 约束: {}",
                    removed_checks.len(),
                    removed_checks.join(", ")
                ),
            });
            ddl = new_ddl;
        }
        let (new_ddl, stripped_80_comments) = strip_mysql8_table_hints(&ddl);
        if stripped_80_comments > 0 {
            changes.push(RewriteChange {
                kind: "compat_57".into(),
                detail: format!("清理 {stripped_80_comments} 处 MySQL 8.0 专属表/索引注释"),
            });
            ddl = new_ddl;
        }
    }

    // 6. 高版本特性残留检测（无法安全自动改写的保留警告）
    if is_mysql_below_8 {
        let lower = ddl.to_ascii_lowercase();
        if lower.contains(" check (") || lower.contains(" check(") {
            warnings.push("源表含 CHECK 约束，目标端 MySQL < 8.0.16 会忽略或报错".into());
        }
        if lower.contains(" invisible") {
            warnings.push("源表含 INVISIBLE 列，目标端 MySQL < 8.0.23 不支持".into());
        }
        if lower.contains("default (") {
            warnings
                .push("源表含表达式默认值 `DEFAULT (expr)`，目标端 MySQL < 8.0.13 不支持".into());
        }
    }
    if opts.target_is_mariadb && ddl.to_ascii_lowercase().contains("json") {
        warnings.push("目标为 MariaDB：JSON 列会被建成 LONGTEXT 别名".into());
    }

    RewriteResult {
        ddl,
        changes,
        warnings,
    }
}

/// 把 `CREATE TABLE `old` (` 换成目标限定名。
fn replace_table_name(ddl: &str, schema: &str, table: &str) -> String {
    let target = format!("{}.{}", quote_ident(schema), quote_ident(table));
    let lower = ddl.to_ascii_lowercase();

    let Some(prefix_idx) = lower.find("create table") else {
        return ddl.to_string();
    };
    let after_prefix = prefix_idx + "create table".len();
    let rest = &ddl[after_prefix..];

    // 跳过 IF NOT EXISTS / 空白
    let trimmed_start = rest.len() - rest.trim_start().len();
    let mut cursor = after_prefix + trimmed_start;
    let lower_rest = ddl[cursor..].to_ascii_lowercase();
    if lower_rest.starts_with("if not exists") {
        cursor += "if not exists".len();
    }
    let tail = &ddl[cursor..];
    let lead_ws = tail.len() - tail.trim_start().len();
    cursor += lead_ws;

    // 解析 `name` 或 name（可能带 schema 前缀）
    let tail = &ddl[cursor..];
    let name_end = match parse_qualified_name_end(tail) {
        Some(end) => end,
        None => return ddl.to_string(),
    };

    format!("{}{}{}", &ddl[..cursor], target, &tail[name_end..])
}

/// 解析一个可能带反引号、可能带 schema 前缀的表名，返回其结束位置（字节）。
fn parse_qualified_name_end(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut last_end = 0;

    loop {
        if i >= bytes.len() {
            return None;
        }
        if bytes[i] == b'`' {
            i += 1;
            loop {
                if i >= bytes.len() {
                    return None;
                }
                if bytes[i] == b'`' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'`' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
        } else {
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
            {
                i += 1;
            }
            if i == last_end {
                return None;
            }
        }
        last_end = i;
        if i < bytes.len() && bytes[i] == b'.' {
            i += 1;
            continue;
        }
        return Some(i);
    }
}

/// 删掉 `AUTO_INCREMENT=12345` 这类表选项，同时清掉多余逗号/空格。
fn strip_auto_increment_option(ddl: &str) -> Option<String> {
    let lower = ddl.to_ascii_lowercase();
    let pos = lower.rfind("auto_increment=")?;
    let bytes = ddl.as_bytes();
    let mut end = pos + "auto_increment=".len();
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    // 同时吃掉后面可能的空格
    let mut full_end = end;
    while full_end < bytes.len() && (bytes[full_end] == b' ' || bytes[full_end] == b'\n') {
        full_end += 1;
    }
    let mut out = String::with_capacity(ddl.len());
    out.push_str(&ddl[..pos]);
    out.push_str(&ddl[full_end..]);
    // 去掉可能残留的行尾空格
    Some(out.trim_end().to_string())
}

/// 移除所有 `CONSTRAINT `x` FOREIGN KEY (...) REFERENCES ...`，返回被移除的约束名。
/// 支持单行和跨行外键约束定义。
fn strip_foreign_keys(ddl: &str) -> (String, Vec<String>) {
    let mut removed = Vec::new();
    let mut out_lines: Vec<String> = Vec::new();

    let had_trailing_newline = ddl.ends_with('\n');
    let lines: Vec<&str> = ddl.lines().collect();

    let mut in_fk = false;

    for line in lines {
        let trimmed = line.trim_start();
        let lower = trimmed.to_ascii_lowercase();

        if in_fk {
            // 如果遇到表定义的结束括号，停止外键跳过
            if trimmed.starts_with(')') {
                in_fk = false;
                out_lines.push(line.to_string());
                continue;
            }
            // 当前行仍是多行外键的一部分，跳过；如果以逗号结尾，说明该外键定义结束
            if trimmed.trim_end().ends_with(',') {
                in_fk = false;
            }
            continue;
        }

        let is_fk_start = (lower.starts_with("constraint")
            && (lower.contains("foreign key") || lower.contains("references")))
            || (lower.starts_with("foreign key")
                && (lower.contains("references") || lower.contains('(')));

        if is_fk_start {
            if let Some(name) = extract_constraint_name(trimmed) {
                removed.push(name);
            } else {
                removed.push("(未命名外键)".into());
            }

            // 如果这一行未以逗号结尾，说明外键定义延续到下一行
            if !trimmed.trim_end().ends_with(',') {
                in_fk = true;
            }
            continue;
        }

        out_lines.push(line.to_string());
    }

    // 若最后一条有效数据行以逗号结尾但后面已无内容，去掉该逗号。
    if let Some(close_idx) = out_lines
        .iter()
        .rposition(|l| l.trim_start().starts_with(')'))
    {
        if close_idx > 0 {
            let prev = out_lines[close_idx - 1].trim_end();
            if prev.ends_with(',') {
                let without = prev.trim_end_matches(',').to_string();
                out_lines[close_idx - 1] = without;
            }
        }
    }

    let mut joined = out_lines.join("\n");
    if had_trailing_newline {
        joined.push('\n');
    }
    (joined, removed)
}

fn extract_constraint_name(line: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let start = lower.find("constraint")? + "constraint".len();
    let rest = line[start..].trim_start();
    if let Some(stripped) = rest.strip_prefix('`') {
        let end = stripped.find('`')?;
        return Some(stripped[..end].to_string());
    }
    let end = rest.find(|c: char| c.is_whitespace())?;
    Some(rest[..end].to_string())
}

/// MySQL 8.0 的 utf8mb4 排序规则在低版本不存在，需要映射。
fn map_collations(
    ddl: &str,
    target_version: (u16, u16, u16),
    is_mariadb: bool,
) -> (String, Vec<String>) {
    let supports_0900 = !is_mariadb && target_version >= (8, 0, 0);
    if supports_0900 {
        return (ddl.to_string(), Vec::new());
    }

    // 8.0 独有 → 通用等价
    const MAP: &[(&str, &str)] = &[
        ("utf8mb4_0900_ai_ci", "utf8mb4_unicode_ci"),
        ("utf8mb4_0900_as_ci", "utf8mb4_unicode_ci"),
        ("utf8mb4_0900_as_cs", "utf8mb4_bin"),
        ("utf8mb4_0900_bin", "utf8mb4_bin"),
        ("utf8mb4_ja_0900_as_cs", "utf8mb4_unicode_ci"),
        ("utf8mb4_zh_0900_as_cs", "utf8mb4_unicode_ci"),
    ];

    let mut out = ddl.to_string();
    let mut applied = Vec::new();
    for (from, to) in MAP {
        if out.to_ascii_lowercase().contains(from) {
            let before = out.clone();
            out = replace_case_insensitive(&out, from, to);
            if out != before {
                applied.push(format!("{from} → {to}"));
            }
        }
    }
    (out, applied)
}

fn replace_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    let lower = haystack.to_ascii_lowercase();
    let needle_lower = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(haystack.len());
    let mut last = 0;
    let mut idx = 0;
    while let Some(found) = lower[idx..].find(&needle_lower) {
        let abs = idx + found;
        out.push_str(&haystack[last..abs]);
        out.push_str(replacement);
        last = abs + needle.len();
        idx = last;
    }
    out.push_str(&haystack[last..]);
    out
}

/// 移除列/索引定义中的 MySQL 8.0 `/*!80023 INVISIBLE */` 与独立的 `INVISIBLE` 关键字（跳过单引号和反引号字面量）。
fn strip_invisible_columns(ddl: &str) -> (String, usize) {
    let mut count = 0usize;
    let mut out = String::with_capacity(ddl.len());
    let had_trailing_newline = ddl.ends_with('\n');

    for (line_idx, line) in ddl.lines().enumerate() {
        if line_idx > 0 {
            out.push('\n');
        }
        let cleaned = strip_token_outside_quotes(line, "/*!80023 invisible */", &mut count);
        let cleaned = strip_token_outside_quotes(&cleaned, "/*!80000 invisible */", &mut count);
        let cleaned = strip_word_outside_quotes(&cleaned, "invisible", &mut count);
        out.push_str(&cleaned);
    }
    if had_trailing_newline {
        out.push('\n');
    }
    (out, count)
}

fn strip_token_outside_quotes(line: &str, needle_lower: &str, count: &mut usize) -> String {
    let lower = line.to_ascii_lowercase();
    let bytes = line.as_bytes();
    let mut in_single = false;
    let mut in_backtick = false;
    let mut out = String::with_capacity(line.len());
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if !in_backtick && b == b'\'' {
            in_single = !in_single;
            out.push('\'');
            i += 1;
            continue;
        }
        if !in_single && b == b'`' {
            in_backtick = !in_backtick;
            out.push('`');
            i += 1;
            continue;
        }
        if !in_single && !in_backtick && lower[i..].starts_with(needle_lower) {
            *count += 1;
            if out.ends_with(' ') {
                out.pop();
            }
            i += needle_lower.len();
            continue;
        }
        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_word_outside_quotes(line: &str, word_lower: &str, count: &mut usize) -> String {
    let lower = line.to_ascii_lowercase();
    let bytes = line.as_bytes();
    let mut in_single = false;
    let mut in_backtick = false;
    let mut out = String::with_capacity(line.len());
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if !in_backtick && b == b'\'' {
            in_single = !in_single;
            out.push('\'');
            i += 1;
            continue;
        }
        if !in_single && b == b'`' {
            in_backtick = !in_backtick;
            out.push('`');
            i += 1;
            continue;
        }
        if !in_single && !in_backtick && lower[i..].starts_with(word_lower) {
            let prev_ok = i == 0 || bytes[i - 1].is_ascii_whitespace();
            let after_idx = i + word_lower.len();
            let next_ok = after_idx >= bytes.len()
                || bytes[after_idx].is_ascii_whitespace()
                || bytes[after_idx] == b',';
            if prev_ok && next_ok {
                *count += 1;
                if out.ends_with(' ') {
                    out.pop();
                }
                i = after_idx;
                continue;
            }
        }
        let ch = line[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// 移除 MySQL 8.0 表级 `CONSTRAINT ... CHECK (...)` 或 `/*!80016 CHECK (...) */` 约束行，并修正前一行尾随逗号。
fn strip_check_constraints(ddl: &str) -> (String, Vec<String>) {
    let mut removed = Vec::new();
    let mut out_lines: Vec<String> = Vec::new();
    let had_trailing_newline = ddl.ends_with('\n');

    for line in ddl.lines() {
        let trimmed = line.trim_start();
        let lower = trimmed.to_ascii_lowercase();
        let is_check_line = (lower.starts_with("constraint")
            && (lower.contains(" check (") || lower.contains(" check(")))
            || lower.starts_with("check (")
            || lower.starts_with("check(")
            || (lower.starts_with("/*!80016") && lower.contains("check"));

        if is_check_line {
            let name = extract_constraint_name(trimmed).unwrap_or_else(|| "(未命名 CHECK)".into());
            removed.push(name);
            continue;
        }
        out_lines.push(line.to_string());
    }

    if !removed.is_empty() {
        if let Some(close_idx) = out_lines
            .iter()
            .rposition(|l| l.trim_start().starts_with(')'))
        {
            if close_idx > 0 {
                let prev = out_lines[close_idx - 1].trim_end();
                if prev.ends_with(',') {
                    out_lines[close_idx - 1] = prev.trim_end_matches(',').to_string();
                }
            }
        }
    }

    let mut joined = out_lines.join("\n");
    if had_trailing_newline {
        joined.push('\n');
    }
    (joined, removed)
}

/// 清理表尾或索引尾的 MySQL 8.0 专属注释（如 `/*!80016 DEFAULT ENCRYPTION='N' */`）。
fn strip_mysql8_table_hints(ddl: &str) -> (String, usize) {
    let mut count = 0usize;
    let mut out = ddl.to_string();
    for pat in [
        "/*!80016 encryption='n' */",
        "/*!80016 encryption='y' */",
        "/*!80016 default encryption='n' */",
        "/*!80016 not enforced */",
    ] {
        let next = strip_token_outside_quotes(&out, pat, &mut count);
        out = next;
    }
    (out, count)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> RewriteOptions {
        RewriteOptions {
            dst_schema: "db_b".into(),
            dst_table: "a".into(),
            strip_auto_increment: true,
            strip_foreign_keys: true,
            map_collation: true,
            compat_57_ddl: true,
            target_version: (8, 0, 36),
            target_is_mariadb: false,
        }
    }

    const SAMPLE: &str = "CREATE TABLE `a` (\n  `id` bigint unsigned NOT NULL AUTO_INCREMENT,\n  `name` varchar(64) COLLATE utf8mb4_0900_ai_ci DEFAULT NULL,\n  PRIMARY KEY (`id`)\n) ENGINE=InnoDB AUTO_INCREMENT=12345 DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci";

    #[test]
    fn replaces_table_name() {
        let r = rewrite_create_table(SAMPLE, &opts());
        assert!(r.ddl.starts_with("CREATE TABLE `db_b`.`a` ("), "{}", r.ddl);
    }

    #[test]
    fn strips_auto_increment() {
        let r = rewrite_create_table(SAMPLE, &opts());
        assert!(!r.ddl.contains("AUTO_INCREMENT=12345"), "{}", r.ddl);
        // 列定义里的 AUTO_INCREMENT 必须保留
        assert!(r
            .ddl
            .contains("`id` bigint unsigned NOT NULL AUTO_INCREMENT"));
    }

    #[test]
    fn maps_collation_for_old_target() {
        let mut o = opts();
        o.target_version = (5, 7, 44);
        let r = rewrite_create_table(SAMPLE, &o);
        assert!(!r.ddl.contains("0900"), "{}", r.ddl);
        assert!(r.ddl.contains("utf8mb4_unicode_ci"));
    }

    #[test]
    fn keeps_collation_for_8_0_target() {
        let r = rewrite_create_table(SAMPLE, &opts());
        assert!(r.ddl.contains("utf8mb4_0900_ai_ci"), "{}", r.ddl);
    }

    #[test]
    fn strips_foreign_key_and_fixes_comma() {
        let ddl = "CREATE TABLE `a` (\n  `id` int NOT NULL,\n  `pid` int DEFAULT NULL,\n  PRIMARY KEY (`id`),\n  CONSTRAINT `fk_p` FOREIGN KEY (`pid`) REFERENCES `p` (`id`)\n) ENGINE=InnoDB";
        let r = rewrite_create_table(ddl, &opts());
        assert!(!r.ddl.contains("FOREIGN KEY"), "{}", r.ddl);
        // 去掉最后一条后，前一条不能留多余逗号
        assert!(r.ddl.contains("PRIMARY KEY (`id`)\n)"), "{}", r.ddl);
        assert!(r
            .changes
            .iter()
            .any(|c| c.kind == "foreign_keys" && c.detail.contains("fk_p")));
    }

    #[test]
    fn strips_multiline_foreign_key() {
        let ddl = "CREATE TABLE `orders` (\n  `id` int NOT NULL,\n  `user_id` int NOT NULL,\n  PRIMARY KEY (`id`),\n  CONSTRAINT `fk_user` FOREIGN KEY (`user_id`)\n    REFERENCES `users` (`id`)\n    ON DELETE CASCADE\n) ENGINE=InnoDB";
        let r = rewrite_create_table(ddl, &opts());
        assert!(!r.ddl.contains("FOREIGN KEY"), "{}", r.ddl);
        assert!(!r.ddl.contains("REFERENCES"), "{}", r.ddl);
        assert!(!r.ddl.contains("ON DELETE CASCADE"), "{}", r.ddl);
        assert!(r.ddl.contains("PRIMARY KEY (`id`)\n)"), "{}", r.ddl);
    }

    #[test]
    fn handles_backticked_and_unquoted_names() {
        let r = rewrite_create_table("CREATE TABLE `weird``name` (`id` int)", &opts());
        assert!(r.ddl.contains("`db_b`.`a`"), "{}", r.ddl);

        let r = rewrite_create_table("CREATE TABLE simple (id int)", &opts());
        assert!(r.ddl.contains("`db_b`.`a`"), "{}", r.ddl);
    }

    #[test]
    fn handles_if_not_exists() {
        let r = rewrite_create_table("CREATE TABLE IF NOT EXISTS `a` (`id` int)", &opts());
        assert!(r.ddl.contains("IF NOT EXISTS `db_b`.`a`"), "{}", r.ddl);
    }

    #[test]
    fn warns_on_low_version_features() {
        let mut o = opts();
        o.target_version = (5, 7, 44);
        o.compat_57_ddl = false;
        let ddl = "CREATE TABLE `a` (\n `id` int,\n `v` int CHECK (v > 0)\n)";
        let r = rewrite_create_table(ddl, &o);
        assert!(r.warnings.iter().any(|w| w.contains("CHECK")));
    }

    #[test]
    fn compat_57_strips_invisible_and_check_constraints() {
        let mut o = opts();
        o.target_version = (5, 7, 44);
        o.compat_57_ddl = true;
        let ddl = "CREATE TABLE `a` (\n  `id` int NOT NULL,\n  `secret` varchar(32) /*!80023 INVISIBLE */ DEFAULT NULL COMMENT 'keep invisible word',\n  `age` int DEFAULT NULL,\n  PRIMARY KEY (`id`),\n  CONSTRAINT `chk_age` CHECK ((`age` >= 0))\n) ENGINE=InnoDB /*!80016 ENCRYPTION='N' */";
        let r = rewrite_create_table(ddl, &o);
        assert!(!r.ddl.contains("80023"), "{}", r.ddl);
        assert!(!r.ddl.contains("chk_age"), "{}", r.ddl);
        assert!(!r.ddl.contains("ENCRYPTION"), "{}", r.ddl);
        assert!(r.ddl.contains("COMMENT 'keep invisible word'"), "{}", r.ddl);
        assert!(r.ddl.contains("PRIMARY KEY (`id`)\n)"), "{}", r.ddl);
        assert!(r.changes.iter().any(|c| c.kind == "compat_57"));
    }
}
