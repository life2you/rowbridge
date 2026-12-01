//! MCP (Model Context Protocol) JSON-RPC 2.0 协议类型定义。
//!
//! 严格遵循 MCP stdio 传输规范（newline-delimited JSON-RPC 2.0），
//! 兼容 2024-11-05、2025-03-26 与 2025-06-18 协议版本。

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const JSONRPC_VERSION: &str = "2.0";

/// 服务端支持的 MCP 协议版本（按新到旧排列）。
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
pub const LATEST_PROTOCOL_VERSION: &str = SUPPORTED_PROTOCOL_VERSIONS[0];

// 标准 JSON-RPC 2.0 错误码
pub const ERR_PARSE_ERROR: i64 = -32700;
pub const ERR_INVALID_REQUEST: i64 = -32600;
pub const ERR_METHOD_NOT_FOUND: i64 = -32601;
pub const ERR_INVALID_PARAMS: i64 = -32602;
pub const ERR_INTERNAL_ERROR: i64 = -32603;

/// 入站 JSON-RPC 2.0 消息（可能是 Request 或 Notification）。
#[derive(Debug, Clone, Deserialize)]
pub struct IncomingMessage {
    #[serde(default)]
    pub jsonrpc: Option<String>,
    #[serde(default)]
    pub id: Option<Value>,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub params: Option<Value>,
}

/// 出站 JSON-RPC 2.0 响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

/// 出站 JSON-RPC 2.0 通知（无 id）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcNotification {
    pub jsonrpc: String,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl JsonRpcResponse {
    pub fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Value, code: i64, message: impl Into<String>, data: Option<Value>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
                data,
            }),
        }
    }
}

impl JsonRpcNotification {
    pub fn progress(
        token: Value,
        progress: f64,
        total: Option<f64>,
        message: Option<String>,
    ) -> Self {
        let mut params = serde_json::Map::new();
        params.insert("progressToken".into(), token);
        params.insert("progress".into(), json!(progress));
        if let Some(t) = total {
            params.insert("total".into(), json!(t));
        }
        if let Some(m) = message {
            params.insert("message".into(), json!(m));
        }
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            method: "notifications/progress".to_string(),
            params: Some(Value::Object(params)),
        }
    }
}

/// MCP 工具行为注解（MCP 2025-03-26+）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolAnnotations {
    pub title: String,
    pub read_only_hint: bool,
    pub destructive_hint: bool,
    pub idempotent_hint: bool,
    pub open_world_hint: bool,
}

/// MCP 工具元数据定义。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub annotations: ToolAnnotations,
}

/// 构造成功的 MCP `tools/call` 结果。
///
/// 同时返回 `content`（可读 JSON 文本）和 `structuredContent`（对象结构），
/// 兼容老版本 MCP 客户端与支持结构化输出的新客户端。
pub fn tool_ok(payload: Value) -> Value {
    let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
    let mut obj = serde_json::Map::new();
    obj.insert("content".into(), json!([{ "type": "text", "text": text }]));
    if payload.is_object() {
        obj.insert("structuredContent".into(), payload);
    }
    obj.insert("isError".into(), json!(false));
    Value::Object(obj)
}

/// 构造失败的 MCP `tools/call` 结果（业务/运行时错误，供 Agent 理解并自纠）。
pub fn tool_err(message: impl Into<String>, details: Option<Value>) -> Value {
    let msg = message.into();
    let payload = match details {
        Some(d) => json!({ "error": msg, "details": d }),
        None => json!({ "error": msg }),
    };
    let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": payload,
        "isError": true
    })
}

/// 协商 MCP 协议版本：若客户端请求的版本受支持则原样返回，否则返回服务端最新支持版本。
pub fn negotiate_protocol_version(client_version: Option<&str>) -> &'static str {
    if let Some(v) = client_version {
        for &supported in SUPPORTED_PROTOCOL_VERSIONS {
            if supported == v {
                return supported;
            }
        }
    }
    LATEST_PROTOCOL_VERSION
}

/// 把 JSON-RPC id 归一化为稳定的字符串键（用于追踪 in-flight 请求取消）。
pub fn request_id_key(id: &Value) -> String {
    match id {
        Value::String(s) => format!("s:{s}"),
        Value::Number(n) => format!("n:{n}"),
        other => format!("o:{other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiates_known_and_unknown_versions() {
        assert_eq!(negotiate_protocol_version(Some("2024-11-05")), "2024-11-05");
        assert_eq!(negotiate_protocol_version(Some("2025-03-26")), "2025-03-26");
        assert_eq!(negotiate_protocol_version(Some("2025-06-18")), "2025-06-18");
        assert_eq!(
            negotiate_protocol_version(Some("2099-01-01")),
            LATEST_PROTOCOL_VERSION
        );
        assert_eq!(negotiate_protocol_version(None), LATEST_PROTOCOL_VERSION);
    }

    #[test]
    fn tool_ok_and_err_shapes() {
        let ok = tool_ok(json!({ "count": 2 }));
        assert_eq!(ok["isError"], false);
        assert_eq!(ok["structuredContent"]["count"], 2);
        assert_eq!(ok["content"][0]["type"], "text");

        let err = tool_err("连接失败", Some(json!({ "code": 2006 })));
        assert_eq!(err["isError"], true);
        assert_eq!(err["structuredContent"]["error"], "连接失败");
        assert_eq!(err["structuredContent"]["details"]["code"], 2006);
    }
}
