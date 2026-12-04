//! `rowbridge-mcp` 二进制黑盒集成测试：
//! 真正拉起子进程通过 stdin/stdout 跑 JSON-RPC 2.0 协议流，
//! 验证脱敏、策略守卫（只读 / 禁 TRUNCATE / 仅已保存数据源）与 stdout 纯净性。

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_rowbridge-mcp")
}

fn make_temp_home(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("rowbridge-mcp-test-{tag}-{nanos}"));
    std::fs::create_dir_all(dir.join(".RowBridge")).unwrap();
    dir
}

fn run_mcp_session(home: &PathBuf, extra_args: &[&str], messages: &[Value]) -> Vec<Value> {
    let mut child = Command::new(bin_path())
        .args(extra_args)
        .env("HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("启动 rowbridge-mcp 失败");

    {
        let stdin = child.stdin.as_mut().unwrap();
        for msg in messages {
            writeln!(stdin, "{}", serde_json::to_string(msg).unwrap()).unwrap();
        }
        stdin.flush().unwrap();
    }
    // 关闭 stdin 触发 EOF
    drop(child.stdin.take());

    let stdout = child.stdout.take().unwrap();
    let reader = BufReader::new(stdout);
    let mut responses = Vec::new();
    for line in reader.lines() {
        let line = line.unwrap();
        if line.trim().is_empty() {
            continue;
        }
        let parsed: Value = serde_json::from_str(&line)
            .unwrap_or_else(|e| panic!("stdout 出现非合法 JSON 行: {e}\n原始行: {line}"));
        assert_eq!(parsed["jsonrpc"], "2.0", "非 JSON-RPC 2.0 响应: {parsed}");
        responses.push(parsed);
    }

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "rowbridge-mcp 非零退出: {:?}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    responses
}

#[test]
fn stdio_initialize_tools_and_redacted_connections() {
    let home = make_temp_home("basic");
    let secret_pwd = "TOP_SECRET_PASSWORD_999";
    let conns_json = json!({
        "connections": [
            {
                "id": "conn_src",
                "name": "测试源库",
                "host": "127.0.0.1",
                "port": 3307,
                "username": "reader",
                "password": secret_pwd,
                "use_tls": false,
                "last_schema": "demo_a"
            }
        ]
    });
    std::fs::write(
        home.join(".RowBridge/connections.json"),
        serde_json::to_string_pretty(&conns_json).unwrap(),
    )
    .unwrap();

    let responses = run_mcp_session(
        &home,
        &[],
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "integration-test", "version": "0.1" }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized"
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list"
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "list_connections",
                    "arguments": {}
                }
            }),
        ],
    );

    assert_eq!(responses.len(), 3);
    assert_eq!(responses[0]["result"]["protocolVersion"], "2025-06-18");
    assert!(responses[0]["result"]["instructions"]
        .as_str()
        .unwrap()
        .contains("locate_pk_range"));

    let tools = responses[1]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 14);
    assert!(tools.iter().any(|t| t["name"] == "locate_pk_range"));
    for t in tools {
        assert!(t["name"].is_string());
        assert!(t["description"].is_string());
        assert_eq!(t["inputSchema"]["type"], "object");
        assert!(t["annotations"]["title"].is_string());
    }

    let raw_conn_resp = serde_json::to_string(&responses[2]).unwrap();
    assert!(
        !raw_conn_resp.contains(secret_pwd),
        "list_connections 响应绝不能泄露明文密码!"
    );
    assert_eq!(responses[2]["result"]["isError"], false);
    assert_eq!(responses[2]["result"]["structuredContent"]["count"], 1);
    assert_eq!(
        responses[2]["result"]["structuredContent"]["connections"][0]["name"],
        "测试源库"
    );

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn stdio_policy_guards_block_restricted_operations() {
    let home = make_temp_home("policy");

    // 1) --disable-truncate + --saved-connections-only
    let responses = run_mcp_session(
        &home,
        &["--disable-truncate", "--saved-connections-only"],
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "sync_tables",
                    "arguments": {
                        "source": "src",
                        "target": "dst",
                        "source_schema": "db_a",
                        "tables": ["orders"],
                        "options": { "truncate_target": true }
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "test_connection",
                    "arguments": {
                        "connection": {
                            "host": "127.0.0.1",
                            "port": 3306,
                            "username": "root",
                            "password": "x"
                        }
                    }
                }
            }),
        ],
    );

    assert_eq!(responses.len(), 2);
    let r1 = responses.iter().find(|r| r["id"] == 1).unwrap();
    assert_eq!(r1["result"]["isError"], true);
    assert!(r1["result"]["structuredContent"]["error"]
        .as_str()
        .unwrap()
        .contains("--disable-truncate"));

    let r2 = responses.iter().find(|r| r["id"] == 2).unwrap();
    assert_eq!(r2["result"]["isError"], true);
    assert!(r2["result"]["structuredContent"]["error"]
        .as_str()
        .unwrap()
        .contains("--saved-connections-only"));

    // 2) --read-only
    let ro_responses = run_mcp_session(
        &home,
        &["--read-only"],
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/list"
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": {
                    "name": "sync_schema",
                    "arguments": {
                        "source": "a",
                        "target": "b",
                        "source_schema": "db",
                        "tables": ["t"]
                    }
                }
            }),
        ],
    );
    let ro_tools = ro_responses[0]["result"]["tools"].as_array().unwrap();
    assert_eq!(ro_tools.len(), 11);
    assert!(ro_tools.iter().any(|t| t["name"] == "diff_schema"));
    assert!(ro_tools.iter().any(|t| t["name"] == "locate_pk_range"));
    assert!(ro_tools.iter().all(|t| t["name"] != "sync_tables"));
    assert_eq!(ro_responses[1]["result"]["isError"], true);
    assert!(ro_responses[1]["result"]["structuredContent"]["error"]
        .as_str()
        .unwrap()
        .contains("--read-only"));

    // 3) locate_pk_range 拒绝危险 filter 与未授权临时连接
    let guard_responses = run_mcp_session(
        &home,
        &["--saved-connections-only"],
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 20,
                "method": "tools/call",
                "params": {
                    "name": "locate_pk_range",
                    "arguments": {
                        "connection": "src",
                        "schema": "db_a",
                        "table": "orders",
                        "filter": "id IN (SELECT id FROM other)"
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 21,
                "method": "tools/call",
                "params": {
                    "name": "locate_pk_range",
                    "arguments": {
                        "connection": { "host": "127.0.0.1", "port": 3306, "username": "root", "password": "x" },
                        "schema": "db_a",
                        "table": "orders",
                        "filter": "created_at >= '2026-11-01'"
                    }
                }
            }),
        ],
    );
    let g1 = guard_responses.iter().find(|r| r["id"] == 20).unwrap();
    assert_eq!(g1["result"]["isError"], true);
    assert!(g1["result"]["structuredContent"]["error"]
        .as_str()
        .unwrap()
        .contains("SELECT"));
    let g2 = guard_responses.iter().find(|r| r["id"] == 21).unwrap();
    assert_eq!(g2["result"]["isError"], true);
    assert!(g2["result"]["structuredContent"]["error"]
        .as_str()
        .unwrap()
        .contains("--saved-connections-only"));

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn stdio_reads_sqlite_task_history_and_logs() {
    let home = make_temp_home("history");
    let db_path = home.join(".RowBridge/rowbridge.db");
    rowbridge_core::store::init_at(db_path).expect("初始化测试 SQLite 失败");
    rowbridge_core::store::record_task_start(
        "task_hist_001",
        "127.0.0.1:3307/shop_src",
        "127.0.0.1:3308/shop_dst",
        "running",
        1_730_000_000_000,
    )
    .unwrap();
    rowbridge_core::store::append_log(
        "task_hist_001",
        1_730_000_000_500,
        "info",
        Some("orders"),
        "完成 420 行",
    )
    .unwrap();
    rowbridge_core::store::record_task_finish(
        "task_hist_001",
        "done",
        420,
        1,
        0,
        650,
        1_730_000_000_650,
        None,
    )
    .unwrap();

    let responses = run_mcp_session(
        &home,
        &[],
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "list_sync_tasks",
                    "arguments": { "limit": 10 }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "get_sync_task",
                    "arguments": {
                        "task_id": "task_hist_001",
                        "include_logs": true,
                        "log_limit": 20
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "control_sync_task",
                    "arguments": {
                        "task_id": "task_hist_001",
                        "action": "cancel"
                    }
                }
            }),
        ],
    );

    let r1 = responses.iter().find(|r| r["id"] == 1).unwrap();
    assert_eq!(r1["result"]["isError"], false);
    assert_eq!(r1["result"]["structuredContent"]["count"], 1);
    assert_eq!(
        r1["result"]["structuredContent"]["tasks"][0]["task_id"],
        "task_hist_001"
    );
    assert_eq!(
        r1["result"]["structuredContent"]["tasks"][0]["trigger_source"],
        "ui"
    );
    assert_eq!(
        r1["result"]["structuredContent"]["tasks"][0]["total_rows"],
        420
    );

    let r2 = responses.iter().find(|r| r["id"] == 2).unwrap();
    assert_eq!(r2["result"]["isError"], false);
    let task = &r2["result"]["structuredContent"]["task"];
    assert_eq!(task["status"], "done");
    assert_eq!(task["trigger_source"], "ui");
    assert_eq!(task["source_schema"], "shop_src");
    assert_eq!(task["target_schema"], "shop_dst");
    assert_eq!(task["logs"][0]["table"], "orders");
    assert_eq!(task["logs"][0]["message"], "完成 420 行");

    // 历史任务不在当前活跃会话中，控制应报错
    let r3 = responses.iter().find(|r| r["id"] == 3).unwrap();
    assert_eq!(r3["result"]["isError"], true);

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn stdio_readonly_target_connection_is_hard_blocked() {
    let home = make_temp_home("readonly-conn");
    let conns_json = json!({
        "connections": [
            {
                "id": "conn_ro",
                "name": "生产只读库",
                "host": "127.0.0.1",
                "port": 3307,
                "username": "reader",
                "password": "secret",
                "use_tls": false,
                "readonly": true,
                "last_schema": "erp"
            },
            {
                "id": "conn_rw",
                "name": "测试目标库",
                "host": "127.0.0.1",
                "port": 3308,
                "username": "writer",
                "password": "secret",
                "use_tls": false,
                "readonly": false,
                "last_schema": "erp"
            }
        ]
    });
    std::fs::write(
        home.join(".RowBridge/connections.json"),
        serde_json::to_string_pretty(&conns_json).unwrap(),
    )
    .unwrap();

    let responses = run_mcp_session(
        &home,
        &["--saved-connections-only"],
        &[
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "list_connections",
                    "arguments": {}
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "sync_tables",
                    "arguments": {
                        "source": "conn_rw",
                        "target": "conn_ro",
                        "source_schema": "erp",
                        "tables": ["orders"]
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "sync_schema",
                    "arguments": {
                        "source": "conn_rw",
                        "target": "conn_ro",
                        "source_schema": "erp",
                        "tables": ["orders"]
                    }
                }
            }),
        ],
    );

    let r1 = responses.iter().find(|r| r["id"] == 1).unwrap();
    assert_eq!(r1["result"]["isError"], false);
    let conns = r1["result"]["structuredContent"]["connections"]
        .as_array()
        .unwrap();
    let ro = conns.iter().find(|c| c["id"] == "conn_ro").unwrap();
    assert_eq!(ro["readonly"], true);

    let r2 = responses.iter().find(|r| r["id"] == 2).unwrap();
    assert_eq!(r2["result"]["isError"], true);
    assert!(
        r2["result"]["structuredContent"]["error"]
            .as_str()
            .unwrap()
            .contains("只读保护"),
        "sync_tables 必须拦截只读目标连接: {r2}"
    );

    let r3 = responses.iter().find(|r| r["id"] == 3).unwrap();
    assert_eq!(r3["result"]["isError"], true);
    assert!(
        r3["result"]["structuredContent"]["error"]
            .as_str()
            .unwrap()
            .contains("只读保护"),
        "sync_schema 必须拦截只读目标连接: {r3}"
    );

    let _ = std::fs::remove_dir_all(&home);
}
