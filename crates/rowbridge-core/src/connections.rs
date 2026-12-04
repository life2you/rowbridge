//! 数据源配置：保存在 `~/.RowBridge/connections.json`。
//!
//! 用可读的 JSON 而不是数据库，方便用户直接查看、备份、手工编辑，
//! 同时也方便 CLI 和 AI Agent 复用已配置的数据源。

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::config::ConnConfig;

/// 一个已保存的数据源。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedConnection {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    /// 明文保存在 connections.json。文件权限 700。
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub use_tls: bool,
    /// 这个数据源最近一次用的库，重新选中时自动带上
    #[serde(default)]
    pub last_schema: Option<String>,
    /// 只读保护：为 true 时禁止作为同步目标写入（代码层硬拦截，防误写生产只读库）
    #[serde(default)]
    pub readonly: bool,
}

impl SavedConnection {
    pub fn to_conn_config(&self, schema: Option<String>) -> ConnConfig {
        ConnConfig {
            host: self.host.clone(),
            port: self.port,
            username: self.username.clone(),
            password: self.password.clone(),
            schema,
            use_tls: self.use_tls,
        }
    }

    /// 脱敏摘要（供 Agent 或日志查看，不暴露密码）
    pub fn safe_summary(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "name": self.name,
            "host": self.host,
            "port": self.port,
            "username": self.username,
            "use_tls": self.use_tls,
            "last_schema": self.last_schema,
            "readonly": self.readonly,
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct File {
    #[serde(default)]
    connections: Vec<SavedConnection>,
}

/// 数据与配置目录：优先使用 `ROWBRIDGE_DATA_DIR` 环境变量（适配 Docker 挂卷 / systemd），
/// 未设置时回退到 `$HOME/.RowBridge`。
pub fn config_dir() -> Result<PathBuf, String> {
    if let Ok(custom) = std::env::var("ROWBRIDGE_DATA_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    let home = std::env::var_os("HOME").ok_or("无法定位用户目录（请设置 HOME 或 ROWBRIDGE_DATA_DIR）")?;
    Ok(PathBuf::from(home).join(".RowBridge"))
}

fn file_path() -> Result<PathBuf, String> {
    Ok(config_dir()?.join("connections.json"))
}

fn load() -> Result<File, String> {
    let p = file_path()?;
    if !p.exists() {
        return Ok(File::default());
    }
    let text =
        std::fs::read_to_string(&p).map_err(|e| format!("读取 {} 失败: {e}", p.display()))?;
    Ok(serde_json::from_str(&text).unwrap_or_default())
}

fn save(f: &File) -> Result<(), String> {
    let dir = config_dir()?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建 {} 失败: {e}", dir.display()))?;
    let p = dir.join("connections.json");
    let text = serde_json::to_string_pretty(f).map_err(|e| e.to_string())?;
    let tmp = dir.join("connections.json.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("写入失败: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &p).map_err(|e| format!("保存失败: {e}"))?;
    Ok(())
}

/// 启动时确保目录存在，并把权限收紧。
pub fn init() -> Result<(), String> {
    let dir = config_dir()?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建 {} 失败: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

pub fn list() -> Result<Vec<SavedConnection>, String> {
    Ok(load()?.connections)
}

/// 根据 ID 或 名称 查找已保存的数据源
pub fn find(name_or_id: &str) -> Option<SavedConnection> {
    let list = list().ok()?;
    list.into_iter()
        .find(|c| c.id == name_or_id || c.name.eq_ignore_ascii_case(name_or_id))
}

pub fn upsert(c: SavedConnection) -> Result<Vec<SavedConnection>, String> {
    let mut f = load()?;
    match f.connections.iter_mut().find(|x| x.id == c.id) {
        Some(existing) => *existing = c,
        None => f.connections.push(c),
    }
    save(&f)?;
    Ok(f.connections)
}

pub fn remove(id: &str) -> Result<Vec<SavedConnection>, String> {
    let mut f = load()?;
    f.connections.retain(|x| x.id != id);
    save(&f)?;
    Ok(f.connections)
}

pub fn remember_schema(id: &str, schema: &str) -> Result<(), String> {
    let mut f = load()?;
    if let Some(c) = f.connections.iter_mut().find(|x| x.id == id) {
        if c.last_schema.as_deref() != Some(schema) {
            c.last_schema = Some(schema.to_string());
            save(&f)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_roundtrips_in_json() {
        let c = SavedConnection {
            id: "t1".into(),
            name: "测试".into(),
            host: "127.0.0.1".into(),
            port: 3307,
            username: "root".into(),
            password: "root123".into(),
            use_tls: false,
            last_schema: None,
            readonly: true,
        };
        let json = serde_json::to_string_pretty(&c).unwrap();
        assert!(json.contains("root123"), "密码必须在 JSON 里: {json}");
        let back: SavedConnection = serde_json::from_str(&json).unwrap();
        assert_eq!(back.password, "root123");
        assert!(back.readonly);

        // 兼容老 JSON（无 readonly 字段时默认 false）
        let legacy: SavedConnection = serde_json::from_str(
            r#"{"id":"l1","name":"legacy","host":"127.0.0.1","port":3306,"username":"u","password":"p"}"#,
        )
        .unwrap();
        assert!(!legacy.readonly);
        assert_eq!(legacy.safe_summary()["readonly"], false);
    }

    #[test]
    fn config_dir_prefers_env_override() {
        let key = "ROWBRIDGE_DATA_DIR";
        let prev = std::env::var_os(key);
        std::env::set_var(key, "/tmp/rowbridge-custom-data");
        assert_eq!(
            config_dir().unwrap(),
            PathBuf::from("/tmp/rowbridge-custom-data")
        );
        match prev {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
    }
}
