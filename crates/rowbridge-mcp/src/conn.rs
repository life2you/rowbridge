//! 连接引用解析：优先复用 `~/.RowBridge/connections.json` 中已保存的数据源，
//! 避免密码暴露到 Agent 对话或日志中。

use rowbridge_core::config::ConnConfig;
use rowbridge_core::connections::{self, SavedConnection};
use serde::Deserialize;
use serde_json::Value;

/// MCP 工具参数中的连接引用。
///
/// 支持两种形态：
/// 1. 简写字符串：已保存的数据源名称或 ID，例如 `"测试库"`；
/// 2. 结构化对象：`{ "connection": "测试库" }`，或临时连接 `{ "host": "...", "port": 3306, "username": "...", "password": "...", "use_tls": false }`。
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ConnRef {
    SavedName(String),
    Object(ConnRefObject),
}

#[derive(Debug, Clone, Deserialize)]
pub struct ConnRefObject {
    /// 引用已保存的数据源名称或 ID（优先于 host/username）
    #[serde(default)]
    pub connection: Option<String>,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub use_tls: bool,
}

fn default_port() -> u16 {
    3306
}

/// 解析后的连接与脱敏展示标签。
#[derive(Debug, Clone)]
pub struct ResolvedConn {
    pub config: ConnConfig,
    /// 面向 Agent/日志的脱敏标签（不含密码）
    pub label: String,
    /// 写入 SQLite 历史表用的端点 `host:port`
    pub endpoint: String,
}

/// 从工具参数里解析连接，支持注入已保存连接列表（便于单元测试）。
pub fn resolve_conn_with_saved(
    conn_ref: &ConnRef,
    saved: &[SavedConnection],
    saved_only: bool,
) -> Result<ResolvedConn, String> {
    match conn_ref {
        ConnRef::SavedName(name) => resolve_saved(name, saved),
        ConnRef::Object(obj) => {
            if let Some(name) = obj
                .connection
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return resolve_saved(name, saved);
            }
            if saved_only {
                return Err(
                    "服务端已启用 --saved-connections-only，只允许使用 ~/.RowBridge/connections.json 中已保存的数据源名称或 ID（请先调用 list_connections 查看）".to_string(),
                );
            }
            let host = obj
                .host
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "缺少连接参数：请提供 connection（已保存数据源名/ID）或 host".to_string())?;
            let username = obj
                .username
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "临时连接缺少 username 参数".to_string())?;

            let cfg = ConnConfig {
                host: host.to_string(),
                port: obj.port,
                username: username.to_string(),
                password: obj.password.clone(),
                schema: None,
                use_tls: obj.use_tls,
            };
            let endpoint = format!("{}:{}", cfg.host, cfg.port);
            let label = format!("{}@{}", cfg.username, endpoint);
            Ok(ResolvedConn {
                config: cfg,
                label,
                endpoint,
            })
        }
    }
}

pub fn resolve_conn(conn_ref: &ConnRef, saved_only: bool) -> Result<ResolvedConn, String> {
    let saved = connections::list().map_err(|e| format!("读取已保存数据源失败: {e}"))?;
    resolve_conn_with_saved(conn_ref, &saved, saved_only)
}

fn resolve_saved(name_or_id: &str, saved: &[SavedConnection]) -> Result<ResolvedConn, String> {
    let needle = name_or_id.trim();
    if needle.is_empty() {
        return Err("数据源名称或 ID 不能为空".to_string());
    }
    let found = saved
        .iter()
        .find(|c| c.id == needle || c.name.eq_ignore_ascii_case(needle));
    match found {
        Some(c) => {
            let endpoint = format!("{}:{}", c.host, c.port);
            let label = format!("{} ({})", c.name, endpoint);
            Ok(ResolvedConn {
                config: c.to_conn_config(None),
                label,
                endpoint,
            })
        }
        None => {
            if saved.is_empty() {
                Err(format!(
                    "未找到已保存的数据源 '{needle}'（当前 ~/.RowBridge/connections.json 为空）"
                ))
            } else {
                let names: Vec<String> = saved
                    .iter()
                    .map(|c| format!("{} (id={})", c.name, c.id))
                    .collect();
                Err(format!(
                    "未找到已保存的数据源 '{needle}'。可用数据源: {}",
                    names.join(", ")
                ))
            }
        }
    }
}

/// 生成供 MCP JSON Schema 复用的连接参数 schema。
pub fn conn_ref_schema(description: &str, saved_only: bool) -> Value {
    if saved_only {
        serde_json::json!({
            "description": format!("{description}。当前仅允许使用 ~/.RowBridge/connections.json 中已保存的数据源名称或 ID（可用 list_connections 查询）"),
            "oneOf": [
                {
                    "type": "string",
                    "description": "已保存的数据源名称或 ID"
                },
                {
                    "type": "object",
                    "properties": {
                        "connection": { "type": "string", "description": "已保存的数据源名称或 ID" }
                    },
                    "required": ["connection"],
                    "additionalProperties": false
                }
            ]
        })
    } else {
        serde_json::json!({
            "description": format!("{description}。推荐直接传已保存的数据源名称或 ID 字符串（可用 list_connections 查询），也支持传临时连接对象"),
            "oneOf": [
                {
                    "type": "string",
                    "description": "已保存的数据源名称或 ID（推荐，无需暴露密码）"
                },
                {
                    "type": "object",
                    "properties": {
                        "connection": { "type": "string", "description": "已保存的数据源名称或 ID（若提供则优先使用）" },
                        "host": { "type": "string", "description": "MySQL 主机地址" },
                        "port": { "type": "integer", "default": 3306, "minimum": 1, "maximum": 65535 },
                        "username": { "type": "string", "description": "MySQL 用户名" },
                        "password": { "type": "string", "default": "", "description": "MySQL 密码" },
                        "use_tls": { "type": "boolean", "default": false, "description": "是否启用 TLS" }
                    },
                    "additionalProperties": false
                }
            ]
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_saved() -> Vec<SavedConnection> {
        vec![SavedConnection {
            id: "conn_1".into(),
            name: "LocalDev".into(),
            host: "127.0.0.1".into(),
            port: 3307,
            username: "root".into(),
            password: "super-secret-password".into(),
            use_tls: false,
            last_schema: Some("app".into()),
        }]
    }

    #[test]
    fn resolves_saved_by_name_case_insensitive_and_id() {
        let saved = sample_saved();
        let r1 = resolve_conn_with_saved(&ConnRef::SavedName("localdev".into()), &saved, true)
            .expect("should match name");
        assert_eq!(r1.config.port, 3307);
        assert_eq!(r1.endpoint, "127.0.0.1:3307");
        assert!(!r1.label.contains("super-secret"));

        let r2 = resolve_conn_with_saved(&ConnRef::SavedName("conn_1".into()), &saved, true)
            .expect("should match id");
        assert_eq!(r2.config.host, "127.0.0.1");
    }

    #[test]
    fn rejects_inline_when_saved_only() {
        let saved = sample_saved();
        let raw: ConnRef = serde_json::from_value(serde_json::json!({
            "host": "10.0.0.1",
            "port": 3306,
            "username": "root",
            "password": "pwd"
        }))
        .unwrap();
        let err = resolve_conn_with_saved(&raw, &saved, true).unwrap_err();
        assert!(err.contains("saved-connections-only"));

        let ok = resolve_conn_with_saved(&raw, &saved, false).unwrap();
        assert_eq!(ok.endpoint, "10.0.0.1:3306");
        assert!(!ok.label.contains("pwd"));
    }

    #[test]
    fn unknown_saved_lists_available_names_without_password() {
        let saved = sample_saved();
        let err =
            resolve_conn_with_saved(&ConnRef::SavedName("missing".into()), &saved, false).unwrap_err();
        assert!(err.contains("LocalDev"));
        assert!(!err.contains("super-secret"));
    }
}
