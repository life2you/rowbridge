//! `rowbridge-mcp` 真实双 MySQL 实例（3307 源 / 3308 目标）端到端集成测试。
//!
//! 前置条件：
//!   cd tests/e2e && docker compose up -d
//!   docker exec -i rowbridge-src mysql -uroot -proot123 < tests/e2e/seed-src.sql
//!
//! 运行方式：
//!   cargo test -p rowbridge-mcp --test mcp_e2e -- --ignored --nocapture

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mysql_async::prelude::*;
use serde_json::{json, Value};

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_rowbridge-mcp")
}

fn make_temp_home(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("rowbridge-mcp-e2e-{tag}-{nanos}"));
    std::fs::create_dir_all(dir.join(".RowBridge")).unwrap();
    let conns = json!({
        "connections": [
            {
                "id": "src_3307",
                "name": "测试源库3307",
                "host": "127.0.0.1",
                "port": 3307,
                "username": "root",
                "password": "root123",
                "use_tls": false,
                "last_schema": "db_a"
            },
            {
                "id": "dst_3308",
                "name": "测试目标库3308",
                "host": "127.0.0.1",
                "port": 3308,
                "username": "root",
                "password": "root123",
                "use_tls": false,
                "last_schema": "db_b"
            }
        ]
    });
    std::fs::write(
        dir.join(".RowBridge/connections.json"),
        serde_json::to_string_pretty(&conns).unwrap(),
    )
    .unwrap();
    dir
}

/// 真实 stdio MCP 客户端包装：支持发一条收一条，并收集服务端推送的 notifications/progress。
struct McpClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
    pub notifications: Vec<Value>,
}

impl McpClient {
    fn spawn(home: &PathBuf, extra_args: &[&str]) -> Self {
        let mut child = Command::new(bin_path())
            .args(extra_args)
            .env("HOME", home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("启动 rowbridge-mcp 失败");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut client = Self {
            child,
            stdin,
            stdout,
            next_id: 1,
            notifications: Vec::new(),
        };
        let init = client.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "mcp-e2e", "version": "1.0" }
            }),
        );
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
        client.notify("notifications/initialized", None);
        client
    }

    fn notify(&mut self, method: &str, params: Option<Value>) {
        let mut msg = json!({ "jsonrpc": "2.0", "method": method });
        if let Some(p) = params {
            msg["params"] = p;
        }
        writeln!(self.stdin, "{}", serde_json::to_string(&msg).unwrap()).unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        writeln!(self.stdin, "{}", serde_json::to_string(&msg).unwrap()).unwrap();
        self.stdin.flush().unwrap();

        loop {
            let mut line = String::new();
            let n = self.stdout.read_line(&mut line).expect("读取 stdout 失败");
            assert!(n > 0, "MCP 服务端提前关闭 stdout");
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let val: Value = serde_json::from_str(trimmed)
                .unwrap_or_else(|e| panic!("非法 JSON-RPC 行: {e}\n{trimmed}"));
            if val.get("id").is_none() {
                // Notification（如 notifications/progress）
                self.notifications.push(val);
                continue;
            }
            assert_eq!(val["id"], id, "收到不匹配的响应 id: {val}");
            return val;
        }
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        self.call_tool_with_progress(name, arguments, None)
    }

    fn call_tool_with_progress(
        &mut self,
        name: &str,
        arguments: Value,
        progress_token: Option<&str>,
    ) -> Value {
        let mut params = json!({
            "name": name,
            "arguments": arguments
        });
        if let Some(tok) = progress_token {
            params["_meta"] = json!({ "progressToken": tok });
        }
        let resp = self.request("tools/call", params);
        assert!(resp.get("error").is_none(), "JSON-RPC 协议层错误: {resp}");
        resp["result"].clone()
    }

    fn close(mut self) {
        drop(self.stdin);
        let status = self.child.wait().unwrap();
        assert!(status.success(), "rowbridge-mcp 退出状态异常: {status:?}");
    }
}

async fn mysql_conn(port: u16) -> mysql_async::Conn {
    let url = format!("mysql://root:root123@127.0.0.1:{port}");
    mysql_async::Conn::new(mysql_async::Opts::from_url(&url).unwrap())
        .await
        .unwrap_or_else(|e| panic!("连接 127.0.0.1:{port} 失败（请先启动 tests/e2e docker compose）: {e}"))
}

#[tokio::test]
#[ignore = "需要本机 3307/3308 双测试 MySQL 实例"]
async fn mcp_full_sync_lifecycle_on_real_mysql() {
    let home = make_temp_home("full");

    // 清理测试目标库
    {
        let mut dst = mysql_conn(3308).await;
        dst.query_drop("DROP DATABASE IF EXISTS db_mcp_schema").await.unwrap();
        dst.query_drop("DROP DATABASE IF EXISTS db_mcp_sync").await.unwrap();
        dst.query_drop("DROP DATABASE IF EXISTS db_mcp_bg").await.unwrap();
        let _ = dst.disconnect().await;
    }

    // 1. 启动 MCP（带 --saved-connections-only 验证全流程免密码引用）
    let mut client = McpClient::spawn(&home, &["--saved-connections-only"]);

    // 1.1 list_connections：验证脱敏
    let conns = client.call_tool("list_connections", json!({}));
    assert_eq!(conns["isError"], false);
    assert_eq!(conns["structuredContent"]["count"], 2);
    assert!(
        !serde_json::to_string(&conns).unwrap().contains("root123"),
        "绝不能泄露密码"
    );

    // 1.2 test_connection
    let t_src = client.call_tool("test_connection", json!({ "connection": "测试源库3307" }));
    assert_eq!(t_src["isError"], false);
    assert_eq!(t_src["structuredContent"]["ok"], true);
    assert!(t_src["structuredContent"]["server_version"]
        .as_str()
        .unwrap()
        .starts_with("8."));

    let t_dst = client.call_tool("test_connection", json!({ "connection": "dst_3308" }));
    assert_eq!(t_dst["isError"], false);
    assert_eq!(t_dst["structuredContent"]["ok"], true);

    // 1.3 list_schemas
    let schemas = client.call_tool("list_schemas", json!({ "connection": "src_3307" }));
    assert_eq!(schemas["isError"], false);
    let schema_names: Vec<&str> = schemas["structuredContent"]["schemas"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert!(schema_names.contains(&"db_a"));

    // 1.4 list_tables（带搜索过滤）
    let pk_tables = client.call_tool(
        "list_tables",
        json!({ "connection": "src_3307", "schema": "db_a", "search": "pk" }),
    );
    assert_eq!(pk_tables["isError"], false);
    let arr = pk_tables["structuredContent"]["tables"].as_array().unwrap();
    let composite = arr.iter().find(|t| t["name"] == "composite_pk").unwrap();
    assert_eq!(composite["syncable"], false);
    assert!(composite["unsupported_reason"]
        .as_str()
        .unwrap()
        .contains("复合主键"));
    let no_pk = arr.iter().find(|t| t["name"] == "no_pk").unwrap();
    assert_eq!(no_pk["syncable"], false);

    // 1.5 describe_table
    let desc = client.call_tool(
        "describe_table",
        json!({ "connection": "src_3307", "schema": "db_a", "table": "generated_col" }),
    );
    assert_eq!(desc["isError"], false);
    assert_eq!(desc["structuredContent"]["syncable"], true);
    assert_eq!(desc["structuredContent"]["pk_column"], "id");
    let copyable: Vec<&str> = desc["structuredContent"]["copyable_columns"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(copyable.contains(&"price"));
    assert!(!copyable.contains(&"total"), "生成列应被排除");

    // 2. 预检与阻塞拦截
    let bad_pf = client.call_tool(
        "preflight_sync",
        json!({
            "source": "src_3307",
            "target": "dst_3308",
            "source_schema": "db_a",
            "target_schema": "db_mcp_sync",
            "tables": ["no_pk", "composite_pk", "str_pk"]
        }),
    );
    assert_eq!(bad_pf["isError"], false);
    assert_eq!(bad_pf["structuredContent"]["can_sync"], false);
    assert_eq!(bad_pf["structuredContent"]["any_blocking_error"], true);

    // 存在阻塞项时 sync_tables 必须拒绝启动
    let blocked_sync = client.call_tool(
        "sync_tables",
        json!({
            "source": "src_3307",
            "target": "dst_3308",
            "source_schema": "db_a",
            "target_schema": "db_mcp_sync",
            "tables": ["no_pk"]
        }),
    );
    assert_eq!(blocked_sync["isError"], true);
    assert!(blocked_sync["structuredContent"]["error"]
        .as_str()
        .unwrap()
        .contains("预检存在阻塞错误"));

    // 同物理表同步必须被拦截
    let same_table = client.call_tool(
        "sync_tables",
        json!({
            "source": "src_3307",
            "target": "src_3307",
            "source_schema": "db_a",
            "target_schema": "db_a",
            "tables": ["simple"]
        }),
    );
    assert_eq!(same_table["isError"], true);

    // 3. sync_schema：纯结构同步（自动建库 + 建表 + 剥离外键 + 缺列自动补齐）
    let schema_res = client.call_tool(
        "sync_schema",
        json!({
            "source": "src_3307",
            "target": "dst_3308",
            "source_schema": "db_a",
            "target_schema": "db_mcp_schema",
            "tables": ["simple", "child_t"]
        }),
    );
    assert_eq!(schema_res["isError"], false, "sync_schema 失败: {schema_res}");
    assert_eq!(
        schema_res["structuredContent"]["report"]["databases_created"][0],
        "db_mcp_schema"
    );
    assert_eq!(
        schema_res["structuredContent"]["report"]["tables_created"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // 核验：0 行数据、无外键约束，并手工删一列测试缺列补齐
    {
        let mut dst = mysql_conn(3308).await;
        let rows: u64 = dst
            .query_first("SELECT COUNT(*) FROM db_mcp_schema.simple")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rows, 0, "sync_schema 不得搬运数据行");
        let fk_cnt: u64 = dst
            .query_first(
                "SELECT COUNT(*) FROM information_schema.table_constraints
                 WHERE table_schema='db_mcp_schema' AND table_name='child_t' AND constraint_type='FOREIGN KEY'",
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fk_cnt, 0, "外键应被剥离");
        dst.query_drop("ALTER TABLE db_mcp_schema.simple DROP COLUMN score")
            .await
            .unwrap();
        let _ = dst.disconnect().await;
    }

    let add_col_res = client.call_tool(
        "sync_schema",
        json!({
            "source": "src_3307",
            "target": "dst_3308",
            "source_schema": "db_a",
            "target_schema": "db_mcp_schema",
            "tables": ["simple"]
        }),
    );
    assert_eq!(add_col_res["isError"], false);
    assert!(
        !add_col_res["structuredContent"]["report"]["columns_added"]
            .as_array()
            .unwrap()
            .is_empty(),
        "应自动补齐缺失的 score 列: {add_col_res}"
    );

    // 4. sync_tables：多表同步 + 逐表覆盖（区间/过滤/重命名/4线程分片）+ MCP progress 推送
    client.notifications.clear();
    let sync_res = client.call_tool_with_progress(
        "sync_tables",
        json!({
            "source": "测试源库3307",
            "target": "测试目标库3308",
            "source_schema": "db_a",
            "target_schema": "db_mcp_sync",
            "tables": [
                "sparse",
                "signed_pk",
                "big_unsigned",
                "types_all",
                {
                    "table": "simple",
                    "dst_table": "simple_filtered",
                    "filter": "score >= 30"
                },
                {
                    "table": "bulk",
                    "start_id": "101",
                    "end_id": "600",
                    "table_parallelism": 4
                }
            ],
            "options": {
                "parallelism": 3,
                "batch_size": 100
            }
        }),
        Some("prog-sync-1"),
    );
    assert_eq!(sync_res["isError"], false, "sync_tables 失败: {sync_res}");
    assert_eq!(sync_res["structuredContent"]["status"], "done");
    assert_eq!(sync_res["structuredContent"]["background"], false);
    let task_id_1 = sync_res["structuredContent"]["task_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        !client.notifications.is_empty(),
        "传入 progressToken 后应收到 notifications/progress 推送"
    );
    assert_eq!(client.notifications[0]["method"], "notifications/progress");
    assert_eq!(
        client.notifications[0]["params"]["progressToken"],
        "prog-sync-1"
    );

    // 核对目标库真实数据一致性
    {
        let mut src = mysql_conn(3307).await;
        let mut dst = mysql_conn(3308).await;

        let sparse_ids: String = dst
            .query_first("SELECT GROUP_CONCAT(id ORDER BY id) FROM db_mcp_sync.sparse")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sparse_ids, "1,100,100000,1000000");

        let signed_ids: String = dst
            .query_first("SELECT GROUP_CONCAT(id ORDER BY id) FROM db_mcp_sync.signed_pk")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(signed_ids, "-100,-1,0,1,50");

        let u64max: String = dst
            .query_first("SELECT CAST(id AS CHAR) FROM db_mcp_sync.big_unsigned WHERE v='u64max'")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(u64max, "18446744073709551615");

        let filtered_names: String = dst
            .query_first("SELECT GROUP_CONCAT(name ORDER BY id) FROM db_mcp_sync.simple_filtered")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(filtered_names, "carol,dave,eve");

        let bulk_cnt: u64 = dst
            .query_first("SELECT COUNT(*) FROM db_mcp_sync.bulk")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bulk_cnt, 500, "区间 [101..=600] 应为精确 500 行");

        let src_sum: i64 = src
            .query_first("SELECT SUM(n) FROM db_a.bulk WHERE id >= 101 AND id <= 600")
            .await
            .unwrap()
            .unwrap();
        let dst_sum: i64 = dst
            .query_first("SELECT SUM(n) FROM db_mcp_sync.bulk")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(src_sum, dst_sum);

        // 核验 types_all 全部 28 列整行 MD5 指纹与源库一致
        let fp_sql = "SELECT MD5(CONCAT_WS('#', id,c_tinyint,c_ubigint,c_decimal,c_float,c_double,HEX(c_bit),c_char,\
            c_varchar,length(c_text),HEX(c_blob),c_json,c_date,c_time,c_datetime,c_timestamp,c_year,\
            c_enum,c_set,HEX(c_binary),HEX(c_varbinary),HEX(c_geometry))) FROM ";
        let src_fp: String = src
            .query_first(format!("{fp_sql}db_a.types_all"))
            .await
            .unwrap()
            .unwrap();
        let dst_fp: String = dst
            .query_first(format!("{fp_sql}db_mcp_sync.types_all"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(src_fp, dst_fp, "types_all 全数据类型逐列指纹必须一致");

        let _ = src.disconnect().await;
        let _ = dst.disconnect().await;
    }

    // 5. 断点续跑（resume 从目标 MAX(id)=600 续同步到 1000）
    let resume_res = client.call_tool(
        "sync_tables",
        json!({
            "source": "src_3307",
            "target": "dst_3308",
            "source_schema": "db_a",
            "target_schema": "db_mcp_sync",
            "tables": ["bulk"],
            "options": {
                "cursor_start": "resume",
                "end_id": "1000",
                "batch_size": 150
            }
        }),
    );
    assert_eq!(resume_res["isError"], false, "resume 失败: {resume_res}");
    {
        let mut src = mysql_conn(3307).await;
        let mut dst = mysql_conn(3308).await;
        let bulk_cnt: u64 = dst
            .query_first("SELECT COUNT(*) FROM db_mcp_sync.bulk")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bulk_cnt, 900, "续跑后 [101..=1000] 应为 900 行");
        let src_sum: i64 = src
            .query_first("SELECT SUM(n) FROM db_a.bulk WHERE id >= 101 AND id <= 1000")
            .await
            .unwrap()
            .unwrap();
        let dst_sum: i64 = dst
            .query_first("SELECT SUM(n) FROM db_mcp_sync.bulk")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(src_sum, dst_sum);
        let _ = src.disconnect().await;
        let _ = dst.disconnect().await;
    }

    // 6. 后台任务（background: true）+ get_sync_task 轮询 + control_sync_task（pause/resume）
    let bg_res = client.call_tool(
        "sync_tables",
        json!({
            "source": "src_3307",
            "target": "dst_3308",
            "source_schema": "db_a",
            "target_schema": "db_mcp_bg",
            "tables": [{ "table": "bulk", "table_parallelism": 2 }],
            "options": {
                "batch_size": 250,
                "adaptive_batch": false
            },
            "background": true
        }),
    );
    assert_eq!(bg_res["isError"], false, "后台启动失败: {bg_res}");
    assert_eq!(bg_res["structuredContent"]["background"], true);
    let bg_task_id = bg_res["structuredContent"]["task_id"]
        .as_str()
        .unwrap()
        .to_string();

    // 尝试 pause / resume（若小表尚未结束则应成功暂停并恢复）
    let pause_resp = client.call_tool(
        "control_sync_task",
        json!({ "task_id": bg_task_id, "action": "pause" }),
    );
    if pause_resp["isError"] == false {
        let resume_ctrl = client.call_tool(
            "control_sync_task",
            json!({ "task_id": bg_task_id, "action": "resume" }),
        );
        assert_eq!(resume_ctrl["isError"], false);
    }

    // 轮询 get_sync_task 直到完成
    let deadline = Instant::now() + Duration::from_secs(30);
    let final_bg = loop {
        let snap = client.call_tool(
            "get_sync_task",
            json!({ "task_id": bg_task_id, "include_logs": true }),
        );
        assert_eq!(snap["isError"], false);
        let st = snap["structuredContent"]["task"]["status"]
            .as_str()
            .unwrap();
        if matches!(st, "done" | "failed" | "cancelled") {
            break snap;
        }
        assert!(Instant::now() < deadline, "后台任务超时未完成: {snap}");
        std::thread::sleep(Duration::from_millis(150));
    };
    assert_eq!(final_bg["structuredContent"]["task"]["status"], "done");
    assert_eq!(final_bg["structuredContent"]["task"]["synced_rows"], 10000);

    {
        let mut dst = mysql_conn(3308).await;
        let cnt: u64 = dst
            .query_first("SELECT COUNT(*) FROM db_mcp_bg.bulk")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cnt, 10000);
        let _ = dst.disconnect().await;
    }

    // 7. list_sync_tasks & 重启新 MCP 进程验证 SQLite 持久化互通
    let list_res = client.call_tool("list_sync_tasks", json!({ "limit": 10 }));
    assert_eq!(list_res["isError"], false);
    assert!(list_res["structuredContent"]["count"].as_u64().unwrap() >= 3);

    client.close();

    // 新起一个干净进程，从 ~/.RowBridge/rowbridge.db 查历史记录和日志
    let mut client2 = McpClient::spawn(&home, &["--read-only"]);
    let hist_list = client2.call_tool("list_sync_tasks", json!({ "limit": 10 }));
    assert_eq!(hist_list["isError"], false);
    assert!(hist_list["structuredContent"]["count"].as_u64().unwrap() >= 3);

    let hist_detail = client2.call_tool(
        "get_sync_task",
        json!({ "task_id": task_id_1, "include_logs": true, "log_limit": 50 }),
    );
    assert_eq!(hist_detail["isError"], false);
    assert_eq!(hist_detail["structuredContent"]["task"]["status"], "done");
    assert_eq!(hist_detail["structuredContent"]["task"]["live"], false);
    assert!(
        !hist_detail["structuredContent"]["task"]["logs"]
            .as_array()
            .unwrap()
            .is_empty(),
        "历史任务日志应已持久化到 SQLite"
    );
    client2.close();

    // 清理测试库与临时 HOME
    {
        let mut dst = mysql_conn(3308).await;
        let _ = dst.query_drop("DROP DATABASE IF EXISTS db_mcp_schema").await;
        let _ = dst.query_drop("DROP DATABASE IF EXISTS db_mcp_sync").await;
        let _ = dst.query_drop("DROP DATABASE IF EXISTS db_mcp_bg").await;
        let _ = dst.disconnect().await;
    }
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
#[ignore = "需要本机 3307/3308 双测试 MySQL 实例"]
async fn mcp_upsert_truncate_and_cancel_resume_on_real_mysql() {
    let home = make_temp_home("ctrl");

    // 准备 50,000 行大表用于实测后台运行中途 cancel + resume 续跑
    {
        let mut src = mysql_conn(3307).await;
        src.query_drop("DROP TABLE IF EXISTS db_a.mcp_cancel_t").await.unwrap();
        src.query_drop(
            "CREATE TABLE db_a.mcp_cancel_t (
                id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
                v VARCHAR(160) NOT NULL,
                PRIMARY KEY (id)
             ) ENGINE=InnoDB",
        )
        .await
        .unwrap();
        src.query_drop("SET SESSION cte_max_recursion_depth = 100000")
            .await
            .unwrap();
        src.query_drop(
            "INSERT INTO db_a.mcp_cancel_t (v)
             WITH RECURSIVE s(n) AS (
               SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 50000
             )
             SELECT CONCAT(REPEAT('z', 120), n) FROM s",
        )
        .await
        .unwrap();
        let _ = src.disconnect().await;

        let mut dst = mysql_conn(3308).await;
        dst.query_drop("DROP DATABASE IF EXISTS db_mcp_ctrl").await.unwrap();
        let _ = dst.disconnect().await;
    }

    let mut client = McpClient::spawn(&home, &["--saved-connections-only"]);

    // 1. UPSERT 幂等覆盖 + truncate_target 清空多余行
    let r1 = client.call_tool(
        "sync_tables",
        json!({
            "source": "src_3307",
            "target": "dst_3308",
            "source_schema": "db_a",
            "target_schema": "db_mcp_ctrl",
            "tables": ["simple"]
        }),
    );
    assert_eq!(r1["isError"], false);

    {
        let mut dst = mysql_conn(3308).await;
        dst.query_drop("UPDATE db_mcp_ctrl.simple SET name='HACKED' WHERE id=2")
            .await
            .unwrap();
        dst.query_drop("INSERT INTO db_mcp_ctrl.simple (id, name, score) VALUES (999, 'extra', 99)")
            .await
            .unwrap();
        let _ = dst.disconnect().await;
    }

    // 常规 UPSERT：被篡改的行恢复，多余行保留
    let r2 = client.call_tool(
        "sync_tables",
        json!({
            "source": "src_3307",
            "target": "dst_3308",
            "source_schema": "db_a",
            "target_schema": "db_mcp_ctrl",
            "tables": ["simple"]
        }),
    );
    assert_eq!(r2["isError"], false);
    {
        let mut dst = mysql_conn(3308).await;
        let name2: String = dst
            .query_first("SELECT name FROM db_mcp_ctrl.simple WHERE id=2")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(name2, "bob");
        let cnt: u64 = dst
            .query_first("SELECT COUNT(*) FROM db_mcp_ctrl.simple")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cnt, 6);
        let _ = dst.disconnect().await;
    }

    // truncate_target: true → 清空多余行，精确回到 5 行
    let r3 = client.call_tool(
        "sync_tables",
        json!({
            "source": "src_3307",
            "target": "dst_3308",
            "source_schema": "db_a",
            "target_schema": "db_mcp_ctrl",
            "tables": [{ "table": "simple", "truncate_target": true }]
        }),
    );
    assert_eq!(r3["isError"], false);
    {
        let mut dst = mysql_conn(3308).await;
        let cnt: u64 = dst
            .query_first("SELECT COUNT(*) FROM db_mcp_ctrl.simple")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cnt, 5);
        let _ = dst.disconnect().await;
    }

    // 2. 后台任务中途 cancel，随后 resume 补齐全部 50,000 行
    let bg = client.call_tool(
        "sync_tables",
        json!({
            "source": "src_3307",
            "target": "dst_3308",
            "source_schema": "db_a",
            "target_schema": "db_mcp_ctrl",
            "tables": ["mcp_cancel_t"],
            "options": {
                "batch_size": 100,
                "adaptive_batch": false
            },
            "background": true
        }),
    );
    assert_eq!(bg["isError"], false);
    let task_id = bg["structuredContent"]["task_id"]
        .as_str()
        .unwrap()
        .to_string();

    // 等它确实写入一部分后再发起 cancel
    let wait_start = Instant::now();
    while wait_start.elapsed() < Duration::from_secs(15) {
        let snap = client.call_tool(
            "get_sync_task",
            json!({ "task_id": task_id, "include_logs": false }),
        );
        let synced = snap["structuredContent"]["task"]["synced_rows"]
            .as_u64()
            .unwrap_or(0);
        let st = snap["structuredContent"]["task"]["status"]
            .as_str()
            .unwrap_or("");
        if synced >= 500 || st != "running" {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
    }

    let cancel_res = client.call_tool(
        "control_sync_task",
        json!({ "task_id": task_id, "action": "cancel" }),
    );
    assert_eq!(cancel_res["isError"], false, "cancel 失败: {cancel_res}");

    let cancelled_snap = loop {
        let snap = client.call_tool(
            "get_sync_task",
            json!({ "task_id": task_id, "include_logs": true }),
        );
        let st = snap["structuredContent"]["task"]["status"]
            .as_str()
            .unwrap();
        if st != "running" && st != "paused" {
            break snap;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(
        cancelled_snap["structuredContent"]["task"]["status"],
        "cancelled",
        "取消后应落入 cancelled 状态: {cancelled_snap}"
    );
    let partial_rows: u64 = {
        let mut dst = mysql_conn(3308).await;
        let c = dst
            .query_first("SELECT COUNT(*) FROM db_mcp_ctrl.mcp_cancel_t")
            .await
            .unwrap()
            .unwrap();
        let _ = dst.disconnect().await;
        c
    };
    assert!(
        partial_rows > 0 && partial_rows < 50_000,
        "应写入部分数据后停止，实际: {partial_rows}"
    );

    // 使用 resume 断点续跑补齐剩余全部行
    let resumed = client.call_tool(
        "sync_tables",
        json!({
            "source": "src_3307",
            "target": "dst_3308",
            "source_schema": "db_a",
            "target_schema": "db_mcp_ctrl",
            "tables": ["mcp_cancel_t"],
            "options": {
                "cursor_start": "resume",
                "batch_size": 1000
            }
        }),
    );
    assert_eq!(resumed["isError"], false, "resume 补齐失败: {resumed}");

    {
        let mut src = mysql_conn(3307).await;
        let mut dst = mysql_conn(3308).await;
        let cnt: u64 = dst
            .query_first("SELECT COUNT(*) FROM db_mcp_ctrl.mcp_cancel_t")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cnt, 50_000, "续跑后应补齐全部 50,000 行");
        let src_sum: u64 = src
            .query_first("SELECT SUM(id) FROM db_a.mcp_cancel_t")
            .await
            .unwrap()
            .unwrap();
        let dst_sum: u64 = dst
            .query_first("SELECT SUM(id) FROM db_mcp_ctrl.mcp_cancel_t")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(src_sum, dst_sum);
        let _ = src.query_drop("DROP TABLE IF EXISTS db_a.mcp_cancel_t").await;
        let _ = dst.query_drop("DROP DATABASE IF EXISTS db_mcp_ctrl").await;
        let _ = src.disconnect().await;
        let _ = dst.disconnect().await;
    }

    client.close();
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
#[ignore = "需要本机 3307/3308 双测试 MySQL 实例"]
async fn mcp_v09_latest_rows_ratelimit_verify_and_detach() {
    let home = make_temp_home("v09");

    // 准备 5000 行测试表 db_a.mcp_v09_t
    {
        let mut src = mysql_conn(3307).await;
        let mut dst = mysql_conn(3308).await;
        dst.query_drop("DROP DATABASE IF EXISTS db_mcp_v09")
            .await
            .unwrap();
        dst.query_drop("DROP DATABASE IF EXISTS db_mcp_v09_detach")
            .await
            .unwrap();
        src.query_drop("DROP TABLE IF EXISTS db_a.mcp_v09_t")
            .await
            .unwrap();
        src.query_drop(
            "CREATE TABLE db_a.mcp_v09_t (
                id BIGINT NOT NULL PRIMARY KEY,
                note VARCHAR(64) NOT NULL
            ) ENGINE=InnoDB",
        )
        .await
        .unwrap();
        let mut values = Vec::with_capacity(500);
        for id in 1..=5000u64 {
            values.push(format!("({id}, 'row_{id}')"));
            if values.len() == 500 {
                let sql = format!("INSERT INTO db_a.mcp_v09_t VALUES {}", values.join(","));
                src.query_drop(sql).await.unwrap();
                values.clear();
            }
        }
        let _ = src.disconnect().await;
        let _ = dst.disconnect().await;
    }

    let mut client = McpClient::spawn(&home, &["--saved-connections-only"]);

    // 1. latest_rows + batch_delay_ms 抽最新 500 行
    let t0 = Instant::now();
    let sync_res = client.call_tool(
        "sync_tables",
        json!({
            "source": "src_3307",
            "target": "dst_3308",
            "source_schema": "db_a",
            "target_schema": "db_mcp_v09",
            "tables": [
                { "table": "mcp_v09_t", "latest_rows": 500 }
            ],
            "options": {
                "batch_size": 100,
                "adaptive_batch": false,
                "batch_delay_ms": 20,
                "max_rows_per_sec": 20000
            }
        }),
    );
    let elapsed = t0.elapsed();
    assert_eq!(sync_res["isError"], false, "latest_rows 同步失败: {sync_res}");
    assert!(
        elapsed >= Duration::from_millis(80),
        "batch_delay_ms=20 应至少延迟 80ms，实际 {:?}",
        elapsed
    );

    {
        let mut dst = mysql_conn(3308).await;
        let (cnt, min_id, max_id): (u64, u64, u64) = dst
            .query_first("SELECT COUNT(*), MIN(id), MAX(id) FROM db_mcp_v09.mcp_v09_t")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cnt, 500);
        assert_eq!(min_id, 4501);
        assert_eq!(max_id, 5000);
        let _ = dst.disconnect().await;
    }

    // 2. verify_sync：范围核验应全部一致
    let verify_ok = client.call_tool(
        "verify_sync",
        json!({
            "source": "src_3307",
            "target": "dst_3308",
            "source_schema": "db_a",
            "target_schema": "db_mcp_v09",
            "tables": [
                { "table": "mcp_v09_t", "start_id": "4501", "end_id": "5000" }
            ],
            "sample_size": 20
        }),
    );
    assert_eq!(verify_ok["isError"], false, "verify_sync 失败: {verify_ok}");
    assert_eq!(verify_ok["structuredContent"]["all_matched"], true);
    assert_eq!(
        verify_ok["structuredContent"]["report"]["tables"][0]["source_count"],
        500
    );
    assert_eq!(
        verify_ok["structuredContent"]["report"]["tables"][0]["target_count"],
        500
    );

    // 篡改目标表首行，验证 verify_sync 能检出列级差异
    {
        let mut dst = mysql_conn(3308).await;
        dst.query_drop("UPDATE db_mcp_v09.mcp_v09_t SET note = 'TAMPERED' WHERE id = 4501")
            .await
            .unwrap();
        let _ = dst.disconnect().await;
    }
    let verify_diff = client.call_tool(
        "verify_sync",
        json!({
            "source": "src_3307",
            "target": "dst_3308",
            "source_schema": "db_a",
            "target_schema": "db_mcp_v09",
            "tables": [
                { "table": "mcp_v09_t", "start_id": "4501", "end_id": "5000" }
            ],
            "sample_size": 20
        }),
    );
    assert_eq!(verify_diff["isError"], false);
    assert_eq!(verify_diff["structuredContent"]["all_matched"], false);
    assert_eq!(
        verify_diff["structuredContent"]["report"]["tables"][0]["mismatched_rows"],
        1
    );
    let diffs = verify_diff["structuredContent"]["report"]["tables"][0]["diffs"]
        .as_array()
        .unwrap();
    assert!(!diffs.is_empty(), "应检测到被篡改的行差异: {verify_diff}");
    assert_eq!(diffs[0]["pk"], "4501");
    assert_eq!(diffs[0]["mismatches"][0]["column"], "note");

    // 3. detach: true 脱离会话后台执行 + 关闭原 MCP 客户端后由新客户端跨进程查询与取消
    let detached = client.call_tool(
        "sync_tables",
        json!({
            "source": "src_3307",
            "target": "dst_3308",
            "source_schema": "db_a",
            "target_schema": "db_mcp_v09_detach",
            "tables": ["mcp_v09_t"],
            "options": {
                "batch_size": 100,
                "adaptive_batch": false,
                "batch_delay_ms": 50
            },
            "detach": true
        }),
    );
    assert_eq!(detached["isError"], false, "detach 启动失败: {detached}");
    assert_eq!(detached["structuredContent"]["detached"], true);
    let detach_task_id = detached["structuredContent"]["task_id"]
        .as_str()
        .unwrap()
        .to_string();

    // 立即关闭原 MCP 客户端，模拟用户关闭 AI 对话
    client.close();

    // 启动第二个全新 MCP 会话，通过 SQLite 观察进度并跨进程取消
    let mut client2 = McpClient::spawn(&home, &["--saved-connections-only"]);
    let wait_start = Instant::now();
    let mut saw_progress = false;
    while wait_start.elapsed() < Duration::from_secs(10) {
        let snap = client2.call_tool(
            "get_sync_task",
            json!({ "task_id": detach_task_id, "include_logs": true }),
        );
        assert_eq!(snap["isError"], false, "新会话查脱离任务失败: {snap}");
        let task = &snap["structuredContent"]["task"];
        let synced = task["synced_rows"].as_u64().unwrap_or(0);
        let tables_len = task["tables"].as_array().map(|a| a.len()).unwrap_or(0);
        if synced >= 100 && tables_len == 1 {
            assert!(
                task["source"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("测试源库3307"),
                "source 应包含展示名: {task}"
            );
            assert!(
                task["target"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("测试目标库3308"),
                "target 应包含展示名: {task}"
            );
            assert_eq!(task["tables"][0]["table"], "mcp_v09_t");
            saw_progress = true;
            break;
        }
        if task["status"] != "running" && task["status"] != "paused" {
            break;
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    assert!(saw_progress, "脱离后台子进程应在原客户端关闭后继续推进并写入逐表进度");

    let ctrl = client2.call_tool(
        "control_sync_task",
        json!({ "task_id": detach_task_id, "action": "cancel" }),
    );
    assert_eq!(ctrl["isError"], false, "跨进程 cancel 失败: {ctrl}");

    let final_status = loop {
        let snap = client2.call_tool(
            "get_sync_task",
            json!({ "task_id": detach_task_id, "include_logs": false }),
        );
        let st = snap["structuredContent"]["task"]["status"]
            .as_str()
            .unwrap()
            .to_string();
        if st != "running" && st != "paused" {
            break st;
        }
        assert!(
            wait_start.elapsed() < Duration::from_secs(20),
            "等待跨进程取消超时"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(final_status, "cancelled", "脱离进程应响应跨进程 cancel 退出");

    client2.close();

    // 清理测试库表
    {
        let mut src = mysql_conn(3307).await;
        let mut dst = mysql_conn(3308).await;
        let _ = src.query_drop("DROP TABLE IF EXISTS db_a.mcp_v09_t").await;
        let _ = dst.query_drop("DROP DATABASE IF EXISTS db_mcp_v09").await;
        let _ = dst
            .query_drop("DROP DATABASE IF EXISTS db_mcp_v09_detach")
            .await;
        let _ = src.disconnect().await;
        let _ = dst.disconnect().await;
    }
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
#[ignore = "需要本机 3307/3308 双测试 MySQL 实例"]
async fn mcp_diff_schema_detects_columns_indexes_and_missing_tables() {
    let home = make_temp_home("diff-schema");
    {
        let mut src = mysql_conn(3307).await;
        let mut dst = mysql_conn(3308).await;
        src.query_drop("DROP DATABASE IF EXISTS db_diff_src")
            .await
            .unwrap();
        dst.query_drop("DROP DATABASE IF EXISTS db_diff_dst")
            .await
            .unwrap();
        src.query_drop("CREATE DATABASE db_diff_src").await.unwrap();
        dst.query_drop("CREATE DATABASE db_diff_dst").await.unwrap();

        src.query_drop(
            "CREATE TABLE db_diff_src.t_same (id BIGINT PRIMARY KEY, title VARCHAR(64) NOT NULL)",
        )
        .await
        .unwrap();
        dst.query_drop(
            "CREATE TABLE db_diff_dst.t_same (id BIGINT PRIMARY KEY, title VARCHAR(64) NOT NULL)",
        )
        .await
        .unwrap();

        src.query_drop(
            "CREATE TABLE db_diff_src.t_diff (
                id BIGINT PRIMARY KEY,
                name VARCHAR(128) NULL,
                email VARCHAR(128) NOT NULL DEFAULT '',
                UNIQUE KEY uk_email (email)
            )",
        )
        .await
        .unwrap();
        dst.query_drop(
            "CREATE TABLE db_diff_dst.t_diff (
                id BIGINT PRIMARY KEY,
                name VARCHAR(64) NOT NULL,
                extra_col INT DEFAULT 0,
                KEY idx_extra (extra_col)
            )",
        )
        .await
        .unwrap();

        src.query_drop("CREATE TABLE db_diff_src.t_missing (id BIGINT PRIMARY KEY, v INT)")
            .await
            .unwrap();
        dst.query_drop("CREATE TABLE db_diff_dst.t_dst_only (id BIGINT PRIMARY KEY)")
            .await
            .unwrap();

        let _ = src.disconnect().await;
        let _ = dst.disconnect().await;
    }

    // 即使在 --read-only 模式下 diff_schema 也必须可用
    let mut client = McpClient::spawn(&home, &["--saved-connections-only", "--read-only"]);
    let res = client.call_tool(
        "diff_schema",
        json!({
            "source": "src_3307",
            "target": "dst_3308",
            "source_schema": "db_diff_src",
            "target_schema": "db_diff_dst"
        }),
    );
    assert_eq!(res["isError"], false, "diff_schema 失败: {res}");
    assert_eq!(res["structuredContent"]["all_identical"], false);
    let rep = &res["structuredContent"]["report"];
    assert_eq!(rep["identical_count"], 1);
    assert_eq!(rep["different_count"], 1);
    assert_eq!(rep["missing_in_target_count"], 1);
    assert_eq!(rep["extra_target_tables"], json!(["t_dst_only"]));

    let tables = rep["tables"].as_array().unwrap();
    let t_diff = tables.iter().find(|t| t["table"] == "t_diff").unwrap();
    assert_eq!(t_diff["status"], "different");
    assert_eq!(t_diff["missing_columns"][0]["name"], "email");
    assert_eq!(t_diff["extra_columns"][0]["name"], "extra_col");
    assert_eq!(t_diff["changed_columns"][0]["column"], "name");
    assert_eq!(t_diff["changed_columns"][0]["risk"], "narrowed");
    assert_eq!(t_diff["missing_indexes"][0]["name"], "uk_email");
    assert_eq!(t_diff["extra_indexes"][0]["name"], "idx_extra");
    assert!(t_diff["suggested_alter_sqls"][0]
        .as_str()
        .unwrap()
        .contains("ADD COLUMN `email`"));

    let t_miss = tables.iter().find(|t| t["table"] == "t_missing").unwrap();
    assert_eq!(t_miss["status"], "missing_in_target");
    assert!(t_miss["suggested_create_ddl"]["ddl"]
        .as_str()
        .unwrap()
        .contains("`db_diff_dst`.`t_missing`"));

    client.close();

    {
        let mut src = mysql_conn(3307).await;
        let mut dst = mysql_conn(3308).await;
        let _ = src.query_drop("DROP DATABASE IF EXISTS db_diff_src").await;
        let _ = dst.query_drop("DROP DATABASE IF EXISTS db_diff_dst").await;
        let _ = src.disconnect().await;
        let _ = dst.disconnect().await;
    }
    let _ = std::fs::remove_dir_all(&home);
}
