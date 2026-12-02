//! MCP stdio 服务器循环：逐行读取 JSON-RPC 2.0 消息、并发派发工具调用、
//! 串行写入 stdout 响应/进度通知，并支持 `notifications/cancelled` 取消在途请求。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::protocol::{
    negotiate_protocol_version, request_id_key, IncomingMessage, JsonRpcNotification,
    JsonRpcResponse, ERR_INVALID_PARAMS, ERR_INVALID_REQUEST, ERR_METHOD_NOT_FOUND,
    ERR_PARSE_ERROR, JSONRPC_VERSION,
};
use crate::tasks::{ProgressReporter, TaskManager};
use crate::tools::{
    execute_tool, is_known_tool, list_tool_definitions, server_instructions, ServerPolicy,
};

enum OutboundMessage {
    Response(JsonRpcResponse),
    Notification(JsonRpcNotification),
}

/// MCP 服务端核心状态（可复用在 stdio 运行时和内存测试中）。
pub struct McpServer {
    policy: ServerPolicy,
    tasks: Arc<TaskManager>,
    in_flight: Arc<Mutex<HashMap<String, CancellationToken>>>,
}

impl McpServer {
    pub fn new(policy: ServerPolicy) -> Self {
        Self {
            policy,
            tasks: Arc::new(TaskManager::new()),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn task_manager(&self) -> Arc<TaskManager> {
        Arc::clone(&self.tasks)
    }

    /// 在任意异步输入/输出流上运行 MCP stdio 循环直到 EOF。
    pub async fn run_io<R, W>(self: Arc<Self>, reader: R, mut writer: W) -> std::io::Result<()>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<OutboundMessage>();
        let (notify_tx, mut notify_rx) = mpsc::unbounded_channel::<JsonRpcNotification>();

        // 桥接进度通知到统一出站通道，保证与响应串行落盘且绝不交错
        let out_tx_for_notify = out_tx.clone();
        let notify_bridge = tokio::spawn(async move {
            while let Some(n) = notify_rx.recv().await {
                if out_tx_for_notify
                    .send(OutboundMessage::Notification(n))
                    .is_err()
                {
                    break;
                }
            }
        });

        let writer_task = tokio::spawn(async move {
            while let Some(msg) = out_rx.recv().await {
                let line = match msg {
                    OutboundMessage::Response(r) => serde_json::to_string(&r),
                    OutboundMessage::Notification(n) => serde_json::to_string(&n),
                };
                if let Ok(mut s) = line {
                    s.push('\n');
                    if writer.write_all(s.as_bytes()).await.is_err() {
                        break;
                    }
                    if writer.flush().await.is_err() {
                        break;
                    }
                }
            }
        });

        let mut lines = reader.lines();
        let mut workers = Vec::new();

        while let Some(line) = lines.next_line().await? {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let msg: IncomingMessage = match serde_json::from_str(trimmed) {
                Ok(m) => m,
                Err(e) => {
                    let _ = out_tx.send(OutboundMessage::Response(JsonRpcResponse::err(
                        Value::Null,
                        ERR_PARSE_ERROR,
                        format!("JSON 解析失败: {e}"),
                        None,
                    )));
                    continue;
                }
            };

            if msg.jsonrpc.as_deref() != Some(JSONRPC_VERSION) {
                if let Some(id) = msg.id {
                    let _ = out_tx.send(OutboundMessage::Response(JsonRpcResponse::err(
                        id,
                        ERR_INVALID_REQUEST,
                        "无效的 jsonrpc 版本，期望 \"2.0\"",
                        None,
                    )));
                }
                continue;
            }

            let Some(method) = msg.method else {
                // 客户端回复给服务端的 response 或无 method 消息，直接忽略
                if let Some(id) = msg.id {
                    let _ = out_tx.send(OutboundMessage::Response(JsonRpcResponse::err(
                        id,
                        ERR_INVALID_REQUEST,
                        "缺少 method 字段",
                        None,
                    )));
                }
                continue;
            };

            // Notification（无 id）
            let Some(id) = msg.id else {
                self.handle_notification(&method, msg.params);
                continue;
            };

            // 轻量同步方法直接就地处理，保证 initialize / ping / tools/list 的严格顺序
            if matches!(method.as_str(), "initialize" | "ping" | "tools/list") {
                let resp = self.handle_sync_request(id, &method, msg.params);
                let _ = out_tx.send(OutboundMessage::Response(resp));
                continue;
            }

            // 耗时工具调用异步并发派发，避免阻塞 ping / get_sync_task / notifications/cancelled
            let server = Arc::clone(&self);
            let out_tx_clone = out_tx.clone();
            let notify_tx_clone = notify_tx.clone();
            let key = request_id_key(&id);
            let req_cancel = CancellationToken::new();
            {
                let mut map = self.in_flight.lock().unwrap();
                map.insert(key.clone(), req_cancel.clone());
            }

            let worker = tokio::spawn(async move {
                let resp = server
                    .handle_async_request(
                        id,
                        &method,
                        msg.params,
                        notify_tx_clone,
                        req_cancel.clone(),
                    )
                    .await;
                {
                    let mut map = server.in_flight.lock().unwrap();
                    map.remove(&key);
                }
                // 按 MCP 规范：若请求已被客户端显式 cancelled，不再回传常规响应
                if !req_cancel.is_cancelled() {
                    let _ = out_tx_clone.send(OutboundMessage::Response(resp));
                }
            });
            workers.push(worker);
        }

        // EOF：等待在途响应收尾，同时取消仍在后台跑的同步任务避免僵尸进程
        for w in workers {
            let _ = w.await;
        }
        self.tasks.cancel_all_running();
        drop(notify_tx);
        let _ = notify_bridge.await;
        drop(out_tx);
        let _ = writer_task.await;
        Ok(())
    }

    pub async fn run_stdio(self: Arc<Self>) -> std::io::Result<()> {
        let stdin = BufReader::new(tokio::io::stdin());
        let stdout = tokio::io::stdout();
        self.run_io(stdin, stdout).await
    }

    fn handle_notification(&self, method: &str, params: Option<Value>) {
        match method {
            "notifications/initialized" => {}
            "notifications/cancelled" => {
                if let Some(req_id) = params.as_ref().and_then(|p| p.get("requestId")) {
                    let key = request_id_key(req_id);
                    if let Some(tok) = self.in_flight.lock().unwrap().get(&key).cloned() {
                        tok.cancel();
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_sync_request(
        &self,
        id: Value,
        method: &str,
        params: Option<Value>,
    ) -> JsonRpcResponse {
        match method {
            "initialize" => {
                let client_version = params
                    .as_ref()
                    .and_then(|p| p.get("protocolVersion"))
                    .and_then(Value::as_str);
                let version = negotiate_protocol_version(client_version);
                JsonRpcResponse::ok(
                    id,
                    json!({
                        "protocolVersion": version,
                        "capabilities": {
                            "tools": {
                                "listChanged": false
                            }
                        },
                        "serverInfo": {
                            "name": "rowbridge-mcp",
                            "version": env!("CARGO_PKG_VERSION")
                        },
                        "instructions": server_instructions(&self.policy)
                    }),
                )
            }
            "ping" => JsonRpcResponse::ok(id, json!({})),
            "tools/list" => {
                let tools = list_tool_definitions(&self.policy);
                JsonRpcResponse::ok(id, json!({ "tools": tools }))
            }
            other => JsonRpcResponse::err(
                id,
                ERR_METHOD_NOT_FOUND,
                format!("不支持的方法: {other}"),
                None,
            ),
        }
    }

    async fn handle_async_request(
        &self,
        id: Value,
        method: &str,
        params: Option<Value>,
        notify_tx: mpsc::UnboundedSender<JsonRpcNotification>,
        request_cancel: CancellationToken,
    ) -> JsonRpcResponse {
        if method != "tools/call" {
            return JsonRpcResponse::err(
                id,
                ERR_METHOD_NOT_FOUND,
                format!("不支持的方法: {method}"),
                None,
            );
        }

        let Some(params_obj) = params.and_then(|v| v.as_object().cloned()) else {
            return JsonRpcResponse::err(
                id,
                ERR_INVALID_PARAMS,
                "tools/call 缺少对象类型的 params",
                None,
            );
        };

        let Some(tool_name) = params_obj.get("name").and_then(Value::as_str) else {
            return JsonRpcResponse::err(
                id,
                ERR_INVALID_PARAMS,
                "tools/call 缺少字符串类型的 params.name",
                None,
            );
        };

        if !is_known_tool(tool_name) {
            return JsonRpcResponse::err(
                id,
                ERR_INVALID_PARAMS,
                format!("未知的工具名称: {tool_name}"),
                None,
            );
        }

        let arguments = params_obj
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));

        let progress_token = params_obj
            .get("_meta")
            .and_then(|m| m.get("progressToken"))
            .cloned();
        let (reporter, _guard) = match progress_token {
            Some(tok) => {
                let (r, g) = ProgressReporter::new(tok, notify_tx);
                (Some(r), Some(g))
            }
            None => (None, None),
        };

        let result = execute_tool(
            tool_name,
            arguments,
            &self.policy,
            Arc::clone(&self.tasks),
            reporter,
            request_cancel,
        )
        .await;

        JsonRpcResponse::ok(id, result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use tokio::io::BufReader;

    async fn roundtrip(policy: ServerPolicy, lines: &[&str]) -> Vec<Value> {
        let input = format!("{}\n", lines.join("\n"));
        let reader = BufReader::new(Cursor::new(input.into_bytes()));
        let (client_read, server_write) = tokio::io::duplex(64 * 1024);

        let server = Arc::new(McpServer::new(policy));
        let run_handle = tokio::spawn(async move { server.run_io(reader, server_write).await });

        let mut out_lines = BufReader::new(client_read).lines();
        let mut responses = Vec::new();
        while let Some(line) = out_lines.next_line().await.unwrap() {
            if !line.trim().is_empty() {
                responses.push(serde_json::from_str::<Value>(&line).unwrap());
            }
        }
        run_handle.await.unwrap().unwrap();
        responses
    }

    #[tokio::test]
    async fn initialize_ping_and_tools_list_flow() {
        let responses = roundtrip(
            ServerPolicy::default(),
            &[
                r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1.0"}}}"#,
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#,
            ],
        )
        .await;

        assert_eq!(responses.len(), 3);
        assert_eq!(responses[0]["id"], 1);
        assert_eq!(responses[0]["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(responses[0]["result"]["serverInfo"]["name"], "rowbridge-mcp");
        assert!(responses[0]["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("preflight_sync"));

        assert_eq!(responses[1]["id"], 2);
        assert_eq!(responses[1]["result"], json!({}));

        assert_eq!(responses[2]["id"], 3);
        let tools = responses[2]["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 12);
    }

    #[tokio::test]
    async fn handles_invalid_json_unknown_method_and_read_only_guard() {
        let responses = roundtrip(
            ServerPolicy {
                read_only: true,
                ..Default::default()
            },
            &[
                r#"not-json"#,
                r#"{"jsonrpc":"2.0","id":1,"method":"unknown/method"}"#,
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"no_such_tool","arguments":{}}}"#,
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"sync_tables","arguments":{}}}"#,
                r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"list_sync_tasks","arguments":{"limit":5}}}"#,
            ],
        )
        .await;

        assert_eq!(responses.len(), 5);
        assert_eq!(responses[0]["error"]["code"], ERR_PARSE_ERROR);

        let by_id = |id: i64| {
            responses
                .iter()
                .find(|r| r["id"] == id)
                .expect("missing response id")
        };
        assert_eq!(by_id(1)["error"]["code"], ERR_METHOD_NOT_FOUND);
        assert_eq!(by_id(2)["error"]["code"], ERR_INVALID_PARAMS);
        assert_eq!(by_id(3)["result"]["isError"], true);
        assert!(by_id(3)["result"]["structuredContent"]["error"]
            .as_str()
            .unwrap()
            .contains("--read-only"));
        assert_eq!(by_id(4)["result"]["isError"], false);
        assert!(by_id(4)["result"]["structuredContent"]["tasks"].is_array());
    }
}
