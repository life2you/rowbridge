//! 本地 SQLite：任务历史、跨进程实时进度、控制指令与日志。
//!
//! 说明：**断点续跑的游标不依赖这里**。真正的断点来自目标表的 `MAX(pk)`，
//! 这里负责：
//! 1. 持久化任务摘要、逐表/分片进度快照、触发来源（`ui` / `mcp` / `cli`）与日志；
//! 2. 跨进程协作：MCP / CLI 周期写入 `progress_json` 与心跳，GPUI「进行中」实时渲染并可下发 `pause` / `resume` / `cancel` 控制指令；
//! 3. 僵尸任务治理：通过 `pid` + `heartbeat_at` 自动识别崩溃/被强杀的进程，将滞留的 `running`/`paused` 任务标为 `interrupted`；
//! 4. 持久化脱敏的 `resume_config_json`（绝不含明文密码），支持界面一键断点续跑。
//!
//! 存储位置与数据源配置一致：`~/.RowBridge/rowbridge.db`。

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

/// 存储位置（进程内固定）。`init()` 成功后才有值。
static DB_PATH: OnceLock<std::path::PathBuf> = OnceLock::new();
/// 单连接 + 互斥锁：所有读写通过 WAL 模式 + busy_timeout 安全串行化。
static DB_CONN: OnceLock<Mutex<Connection>> = OnceLock::new();

#[allow(dead_code)]
fn path() -> std::path::PathBuf {
    DB_PATH
        .get()
        .cloned()
        .unwrap_or_else(|| std::env::temp_dir().join("rowbridge-fallback.db"))
}

/// 跨进程共享的分片进度快照。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct StoreShardProgress {
    pub index: usize,
    pub total: usize,
    pub range: String,
    pub rows: u64,
    pub cursor: String,
    pub rps: f64,
    pub percent: f32,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 跨进程共享的逐表进度快照（存入 `tasks.progress_json`）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct StoreTableProgress {
    pub table: String,
    pub target_table: String,
    pub planned: u64,
    pub rows: u64,
    pub cursor: String,
    pub rps: f64,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shards: Vec<StoreShardProgress>,
}

/// 脱敏的断点续跑配置（仅保存连接 ID，绝不包含明文密码）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResumeTaskConfig {
    pub src_conn_id: Option<String>,
    pub dst_conn_id: Option<String>,
    pub source_schema: String,
    pub target_schema: String,
    pub tables: Vec<crate::config::TableTaskConfig>,
    pub options: crate::config::TaskOptions,
}

/// 任务启动落库的结构化元数据。
pub struct TaskStartMeta<'a> {
    pub id: &'a str,
    pub src: &'a str,
    pub dst: &'a str,
    pub src_name: &'a str,
    pub dst_name: &'a str,
    pub status: &'a str,
    pub started_at: i64,
    pub trigger_source: &'a str,
    pub pid: Option<u32>,
    pub progress_json: Option<&'a str>,
    pub resume_config_json: Option<&'a str>,
}

/// 启动时调用一次。建目录、开库、建表并增量迁移列。
pub fn init() -> Result<(), String> {
    let dir = crate::connections::config_dir()?;
    let db = dir.join("rowbridge.db");
    init_at(db)
}

/// 指定路径初始化（测试用，避免污染真实 ~/.RowBridge）。
pub fn init_at(db: std::path::PathBuf) -> Result<(), String> {
    if let Some(dir) = db.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建数据目录失败: {e}"))?;
    }
    let _ = DB_PATH.set(db.clone());

    let conn = Connection::open(&db).map_err(|e| format!("打开数据库失败: {e}"))?;
    conn.execute_batch(
        r#"
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA busy_timeout = 5000;

        CREATE TABLE IF NOT EXISTS tasks (
            id TEXT PRIMARY KEY,
            src TEXT NOT NULL,
            dst TEXT NOT NULL,
            status TEXT NOT NULL,
            total_rows INTEGER NOT NULL DEFAULT 0,
            succeeded INTEGER NOT NULL DEFAULT 0,
            failed INTEGER NOT NULL DEFAULT 0,
            elapsed_ms INTEGER NOT NULL DEFAULT 0,
            started_at INTEGER NOT NULL,
            finished_at INTEGER,
            error TEXT,
            trigger_source TEXT NOT NULL DEFAULT 'ui',
            src_name TEXT NOT NULL DEFAULT '',
            dst_name TEXT NOT NULL DEFAULT '',
            progress_json TEXT,
            pid INTEGER,
            heartbeat_at INTEGER,
            control_cmd TEXT,
            resume_config_json TEXT
        );

        CREATE TABLE IF NOT EXISTS task_logs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            task_id TEXT NOT NULL,
            ts INTEGER NOT NULL,
            level TEXT NOT NULL,
            table_name TEXT,
            message TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_logs_task ON task_logs(task_id, id);
        "#,
    )
    .map_err(|e| format!("初始化表结构失败: {e}"))?;

    ensure_tasks_columns(&conn)?;

    let _ = DB_CONN.set(Mutex::new(conn));
    Ok(())
}

fn ensure_tasks_columns(conn: &Connection) -> Result<(), String> {
    let mut stmt = conn
        .prepare("PRAGMA table_info(tasks)")
        .map_err(|e| format!("检查 tasks 表结构失败: {e}"))?;
    let mut rows = stmt
        .query([])
        .map_err(|e| format!("读取 tasks 列信息失败: {e}"))?;
    let mut existing = HashSet::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let name: String = row.get(1).map_err(|e| e.to_string())?;
        existing.insert(name.to_ascii_lowercase());
    }
    drop(rows);
    drop(stmt);

    const MIGRATIONS: &[(&str, &str)] = &[
        (
            "trigger_source",
            "ALTER TABLE tasks ADD COLUMN trigger_source TEXT NOT NULL DEFAULT 'ui'",
        ),
        (
            "src_name",
            "ALTER TABLE tasks ADD COLUMN src_name TEXT NOT NULL DEFAULT ''",
        ),
        (
            "dst_name",
            "ALTER TABLE tasks ADD COLUMN dst_name TEXT NOT NULL DEFAULT ''",
        ),
        ("progress_json", "ALTER TABLE tasks ADD COLUMN progress_json TEXT"),
        ("pid", "ALTER TABLE tasks ADD COLUMN pid INTEGER"),
        ("heartbeat_at", "ALTER TABLE tasks ADD COLUMN heartbeat_at INTEGER"),
        ("control_cmd", "ALTER TABLE tasks ADD COLUMN control_cmd TEXT"),
        (
            "resume_config_json",
            "ALTER TABLE tasks ADD COLUMN resume_config_json TEXT",
        ),
    ];

    for (col, sql) in MIGRATIONS {
        if !existing.contains(*col) {
            conn.execute(sql, [])
                .map_err(|e| format!("为 tasks 表新增 {col} 列失败: {e}"))?;
        }
    }
    Ok(())
}

/// 归一化触发来源标识；兼容老库未显式落库时的 `mcp_task_*` / `cli_task_*` 命名。
pub fn normalize_trigger_source(raw: Option<&str>, task_id: &str) -> String {
    match raw
        .map(str::trim)
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "mcp" => "mcp".to_string(),
        "cli" => "cli".to_string(),
        "ui" => {
            if task_id.starts_with("mcp_task_") {
                "mcp".to_string()
            } else if task_id.starts_with("cli_task_") {
                "cli".to_string()
            } else {
                "ui".to_string()
            }
        }
        other if !other.is_empty() => other.to_string(),
        _ => {
            if task_id.starts_with("mcp_task_") {
                "mcp".to_string()
            } else if task_id.starts_with("cli_task_") {
                "cli".to_string()
            } else {
                "ui".to_string()
            }
        }
    }
}

fn with_conn<T>(f: impl FnOnce(&Connection) -> Result<T, String>) -> Result<T, String> {
    let conn = DB_CONN.get().ok_or_else(|| "SQLite 未初始化".to_string())?;
    let guard = conn.lock().map_err(|_| "SQLite 连接被占用".to_string())?;
    f(&guard)
}

/// 一行任务摘要。
#[derive(Debug, Clone, serde::Serialize)]
pub struct TaskSummary {
    pub id: String,
    pub src: String,
    pub dst: String,
    pub status: String,
    pub total_rows: u64,
    pub succeeded: usize,
    pub failed: usize,
    pub elapsed_ms: u64,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub error: Option<String>,
    /// 触发来源：`ui`（界面）/ `mcp`（MCP Agent）/ `cli`
    pub trigger_source: String,
    /// 源数据源展示名（空时回退 src）
    pub src_name: String,
    /// 目标数据源展示名（空时回退 dst）
    pub dst_name: String,
    /// 逐表/分片实时进度 JSON（序列化自 `Vec<StoreTableProgress>`）
    pub progress_json: Option<String>,
    /// 执行该任务的进程 PID（用于僵尸检测）
    pub pid: Option<u32>,
    /// 最近心跳毫秒时间戳
    pub heartbeat_at: Option<i64>,
    /// 待消费的跨进程控制指令（`pause` / `resume` / `cancel`）
    pub control_cmd: Option<String>,
    /// 脱敏断点续跑配置 JSON（序列化自 `ResumeTaskConfig`）
    pub resume_config_json: Option<String>,
}

impl TaskSummary {
    pub fn parsed_progress(&self) -> Vec<StoreTableProgress> {
        self.progress_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<Vec<StoreTableProgress>>(s).ok())
            .unwrap_or_default()
    }

    pub fn parsed_resume_config(&self) -> Option<ResumeTaskConfig> {
        self.resume_config_json
            .as_deref()
            .and_then(|s| serde_json::from_str::<ResumeTaskConfig>(s).ok())
    }
}

/// 任务建立时落库（默认来源按 ID 推断或 `ui`）。
pub fn record_task_start(
    id: &str,
    src: &str,
    dst: &str,
    status: &str,
    started_at: i64,
) -> Result<(), String> {
    let source = normalize_trigger_source(None, id);
    record_task_start_with_source(id, src, dst, status, started_at, &source)
}

/// 任务建立时落库，并明确记录触发来源（`ui` / `mcp` / `cli`）。
pub fn record_task_start_with_source(
    id: &str,
    src: &str,
    dst: &str,
    status: &str,
    started_at: i64,
    trigger_source: &str,
) -> Result<(), String> {
    let meta = TaskStartMeta {
        id,
        src,
        dst,
        src_name: "",
        dst_name: "",
        status,
        started_at,
        trigger_source,
        pid: Some(std::process::id()),
        progress_json: None,
        resume_config_json: None,
    };
    record_task_start_meta(&meta)
}

/// 任务建立时落库（完整元数据，包含展示名、PID、初始进度与续跑配置）。
pub fn record_task_start_meta(meta: &TaskStartMeta<'_>) -> Result<(), String> {
    let normalized = normalize_trigger_source(Some(meta.trigger_source), meta.id);
    let pid_i64 = meta.pid.map(|p| p as i64);
    with_conn(|conn| {
        conn.execute(
            "INSERT INTO tasks (
                id, src, dst, status, started_at, trigger_source,
                src_name, dst_name, progress_json, pid, heartbeat_at, control_cmd, resume_config_json
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, NULL, ?12)
             ON CONFLICT(id) DO UPDATE SET
                 src=excluded.src,
                 dst=excluded.dst,
                 status=excluded.status,
                 trigger_source=excluded.trigger_source,
                 src_name=excluded.src_name,
                 dst_name=excluded.dst_name,
                 progress_json=COALESCE(excluded.progress_json, tasks.progress_json),
                 pid=excluded.pid,
                 heartbeat_at=excluded.heartbeat_at,
                 control_cmd=NULL,
                 resume_config_json=COALESCE(excluded.resume_config_json, tasks.resume_config_json)",
            params![
                meta.id,
                meta.src,
                meta.dst,
                meta.status,
                meta.started_at,
                normalized,
                meta.src_name,
                meta.dst_name,
                meta.progress_json,
                pid_i64,
                meta.started_at,
                meta.resume_config_json,
            ],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    })
}

/// 运行中周期性刷新任务进度（向后兼容接口）。
pub fn record_task_progress(
    id: &str,
    status: &str,
    total_rows: u64,
    succeeded: usize,
    failed: usize,
    elapsed_ms: u64,
) -> Result<(), String> {
    record_task_progress_snapshot(
        id,
        status,
        total_rows,
        succeeded,
        failed,
        elapsed_ms,
        None,
        now_ms_inner(),
    )
}

/// 运行中周期性刷新任务进度、逐表快照 JSON 与进程心跳。
#[allow(clippy::too_many_arguments)]
pub fn record_task_progress_snapshot(
    id: &str,
    status: &str,
    total_rows: u64,
    succeeded: usize,
    failed: usize,
    elapsed_ms: u64,
    progress_json: Option<&str>,
    heartbeat_at: i64,
) -> Result<(), String> {
    with_conn(|conn| {
        conn.execute(
            "UPDATE tasks
             SET status=?2, total_rows=?3, succeeded=?4, failed=?5, elapsed_ms=?6,
                 progress_json=COALESCE(?7, progress_json),
                 heartbeat_at=?8
             WHERE id=?1",
            params![
                id,
                status,
                total_rows as i64,
                succeeded as i64,
                failed as i64,
                elapsed_ms as i64,
                progress_json,
                heartbeat_at,
            ],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    })
}

/// 任务终态落库（向后兼容接口）。
#[allow(clippy::too_many_arguments)]
pub fn record_task_finish(
    id: &str,
    status: &str,
    total_rows: u64,
    succeeded: usize,
    failed: usize,
    elapsed_ms: u64,
    finished_at: i64,
    error: Option<&str>,
) -> Result<(), String> {
    record_task_finish_with_progress(
        id,
        status,
        total_rows,
        succeeded,
        failed,
        elapsed_ms,
        finished_at,
        error,
        None,
    )
}

/// 任务终态落库并刷新最终逐表进度快照，同时清空待消费的 control_cmd。
#[allow(clippy::too_many_arguments)]
pub fn record_task_finish_with_progress(
    id: &str,
    status: &str,
    total_rows: u64,
    succeeded: usize,
    failed: usize,
    elapsed_ms: u64,
    finished_at: i64,
    error: Option<&str>,
    progress_json: Option<&str>,
) -> Result<(), String> {
    with_conn(|conn| {
        conn.execute(
            "UPDATE tasks SET status=?2, total_rows=?3, succeeded=?4, failed=?5,
                    elapsed_ms=?6, finished_at=?7, error=?8,
                    progress_json=COALESCE(?9, progress_json),
                    heartbeat_at=?7,
                    control_cmd=NULL
             WHERE id=?1",
            params![
                id,
                status,
                total_rows as i64,
                succeeded as i64,
                failed as i64,
                elapsed_ms as i64,
                finished_at,
                error,
                progress_json,
            ],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    })
}

/// 向外部正在运行的任务写入控制指令（`pause` / `resume` / `cancel`）。
pub fn send_control_cmd(id: &str, cmd: &str) -> Result<(), String> {
    if !matches!(cmd, "pause" | "resume" | "cancel") {
        return Err(format!("无效的控制指令: {cmd}"));
    }
    with_conn(|conn| {
        let updated = conn
            .execute(
                "UPDATE tasks SET control_cmd=?2 WHERE id=?1 AND status IN ('running', 'paused')",
                params![id, cmd],
            )
            .map_err(|e| e.to_string())?;
        if updated == 0 {
            return Err(format!("任务 '{id}' 不存在或已结束，无法下发 {cmd}"));
        }
        Ok(())
    })
}

/// 原子读取并清空指定任务待执行的跨进程控制指令。
pub fn take_control_cmd(id: &str) -> Result<Option<String>, String> {
    with_conn(|conn| {
        let mut stmt = conn
            .prepare("SELECT control_cmd FROM tasks WHERE id=?1")
            .map_err(|e| e.to_string())?;
        let cmd: Option<String> = stmt
            .query_row(params![id], |row| row.get(0))
            .ok()
            .flatten();
        if cmd.is_some() {
            let _ = conn.execute("UPDATE tasks SET control_cmd=NULL WHERE id=?1", params![id]);
        }
        Ok(cmd)
    })
}

/// 零依赖检查本机进程 PID 是否仍存活（Unix 使用 `kill(pid, 0)`）。
pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        let rc = unsafe { kill(pid as i32, 0) };
        if rc == 0 {
            return true;
        }
        // EPERM (1) 表示进程存在但无权发信号；ESRCH (3) 表示进程不存在。
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        errno == 1
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

/// 扫描并修复异常退出/崩溃遗留的僵尸 `running`/`paused` 任务。
///
/// 判定条件（任一满足即视为已中断）：
/// 1. 记录了 `pid`，且该 `pid != 当前进程` 且 `!is_pid_alive(pid)`；
/// 2. 未记录 `pid`（或心跳超时 `now_ms - heartbeat_at > stale_timeout_ms`），且非当前进程正在跑的任务。
///
/// 返回本次被标记为 `interrupted` 的任务数。
pub fn reconcile_stale_tasks(now_ms: i64, stale_timeout_ms: i64) -> Result<usize, String> {
    let my_pid = std::process::id();
    with_conn(|conn| {
        let mut stmt = conn
            .prepare(
                "SELECT id, pid, heartbeat_at, started_at
                 FROM tasks
                 WHERE status IN ('running', 'paused')",
            )
            .map_err(|e| e.to_string())?;
        let mut stale_ids: Vec<(String, String)> = Vec::new();
        let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let id: String = row.get(0).map_err(|e| e.to_string())?;
            let pid: Option<i64> = row.get(1).ok().flatten();
            let hb: Option<i64> = row.get(2).ok().flatten();
            let started: i64 = row.get(3).unwrap_or(0);

            if let Some(p) = pid.filter(|&v| v > 0) {
                let p_u32 = p as u32;
                if p_u32 == my_pid {
                    continue;
                }
                if !is_pid_alive(p_u32) {
                    stale_ids.push((
                        id,
                        format!("检测到执行进程 (PID {p_u32}) 已退出，任务标记为已中断（可断点续跑）"),
                    ));
                    continue;
                }
            }

            let last_seen = hb.unwrap_or(started);
            if last_seen > 0 && now_ms.saturating_sub(last_seen) > stale_timeout_ms {
                stale_ids.push((
                    id,
                    "任务心跳超时未更新，已自动标记为已中断（可断点续跑）".to_string(),
                ));
            }
        }
        drop(rows);
        drop(stmt);

        for (id, reason) in &stale_ids {
            let _ = conn.execute(
                "UPDATE tasks SET status='interrupted', finished_at=?2, error=?3, control_cmd=NULL
                 WHERE id=?1 AND status IN ('running', 'paused')",
                params![id, now_ms, reason],
            );
            let _ = conn.execute(
                "INSERT INTO task_logs (task_id, ts, level, table_name, message)
                 VALUES (?1, ?2, 'warn', NULL, ?3)",
                params![id, now_ms, reason],
            );
        }
        Ok(stale_ids.len())
    })
}

/// 追加一条任务日志。每个日志项单独落库（低频操作）。
pub fn append_log(
    task_id: &str,
    ts: i64,
    level: &str,
    table: Option<&str>,
    message: &str,
) -> Result<(), String> {
    with_conn(|conn| {
        conn.execute(
            "INSERT INTO task_logs (task_id, ts, level, table_name, message)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![task_id, ts, level, table, message],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    })
}

/// 删除任务及其日志（「删除记录」按钮）。
pub fn remove_task(id: &str) -> Result<(), String> {
    with_conn(|conn| {
        conn.execute("DELETE FROM task_logs WHERE task_id=?1", params![id])
            .map_err(|e| e.to_string())?;
        conn.execute("DELETE FROM tasks WHERE id=?1", params![id])
            .map_err(|e| e.to_string())?;
        Ok(())
    })
}

/// 按 ID 查询单条任务摘要。
pub fn get_task_summary(id: &str) -> Result<Option<TaskSummary>, String> {
    with_conn(|conn| {
        let mut stmt = conn
            .prepare(
                "SELECT id, src, dst, status, total_rows, succeeded, failed, elapsed_ms,
                        started_at, finished_at, error, trigger_source,
                        src_name, dst_name, progress_json, pid, heartbeat_at, control_cmd, resume_config_json
                 FROM tasks WHERE id = ?1",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = stmt.query(params![id]).map_err(|e| e.to_string())?;
        if let Some(row) = rows.next().map_err(|e| e.to_string())? {
            Ok(Some(row_to_summary(row)?))
        } else {
            Ok(None)
        }
    })
}

/// 最近的任务摘要，新在前。
pub fn recent_tasks(limit: usize) -> Result<Vec<TaskSummary>, String> {
    with_conn(|conn| {
        let mut stmt = conn
            .prepare(
                "SELECT id, src, dst, status, total_rows, succeeded, failed, elapsed_ms,
                        started_at, finished_at, error, trigger_source,
                        src_name, dst_name, progress_json, pid, heartbeat_at, control_cmd, resume_config_json
                 FROM tasks ORDER BY started_at DESC LIMIT ?1",
            )
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        let mut rows = stmt
            .query(params![limit as i64])
            .map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            out.push(row_to_summary(row)?);
        }
        Ok(out)
    })
}

fn row_to_summary(row: &rusqlite::Row<'_>) -> Result<TaskSummary, String> {
    let id: String = row.get(0).map_err(|e| e.to_string())?;
    let raw_source: Option<String> = row.get(11).ok();
    let trigger_source = normalize_trigger_source(raw_source.as_deref(), &id);
    let pid: Option<u32> = row
        .get::<_, Option<i64>>(15)
        .ok()
        .flatten()
        .and_then(|v| u32::try_from(v).ok());
    Ok(TaskSummary {
        id,
        src: row.get(1).map_err(|e| e.to_string())?,
        dst: row.get(2).map_err(|e| e.to_string())?,
        status: row.get(3).map_err(|e| e.to_string())?,
        total_rows: row.get::<_, i64>(4).map_err(|e| e.to_string())?.max(0) as u64,
        succeeded: row.get::<_, i64>(5).map_err(|e| e.to_string())?.max(0) as usize,
        failed: row.get::<_, i64>(6).map_err(|e| e.to_string())?.max(0) as usize,
        elapsed_ms: row.get::<_, i64>(7).map_err(|e| e.to_string())?.max(0) as u64,
        started_at: row.get(8).map_err(|e| e.to_string())?,
        finished_at: row.get(9).map_err(|e| e.to_string())?,
        error: row.get(10).map_err(|e| e.to_string())?,
        trigger_source,
        src_name: row.get::<_, String>(12).unwrap_or_default(),
        dst_name: row.get::<_, String>(13).unwrap_or_default(),
        progress_json: row.get(14).ok().flatten(),
        pid,
        heartbeat_at: row.get(16).ok().flatten(),
        control_cmd: row.get(17).ok().flatten(),
        resume_config_json: row.get(18).ok().flatten(),
    })
}

/// 一条历史日志。
#[derive(Debug, Clone, serde::Serialize)]
pub struct LogRow {
    pub ts: i64,
    pub level: String,
    pub table_name: Option<String>,
    pub message: String,
}

/// 某任务的历史日志（旧在前）。
pub fn task_logs(task_id: &str, limit: usize) -> Result<Vec<LogRow>, String> {
    with_conn(|conn| {
        let mut stmt = conn
            .prepare(
                "SELECT ts, level, table_name, message FROM task_logs
                 WHERE task_id = ?1 ORDER BY id ASC LIMIT ?2",
            )
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        let mut rows = stmt
            .query(params![task_id, limit as i64])
            .map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            out.push(LogRow {
                ts: row.get(0).map_err(|e| e.to_string())?,
                level: row.get(1).map_err(|e| e.to_string())?,
                table_name: row.get(2).map_err(|e| e.to_string())?,
                message: row.get(3).map_err(|e| e.to_string())?,
            });
        }
        Ok(out)
    })
}

fn now_ms_inner() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_with_temp_db() {
        static LOCK: Mutex<()> = Mutex::new(());
        let _g = LOCK.lock().unwrap();

        if DB_PATH.get().is_none() {
            let p = path();
            assert!(
                p.to_string_lossy().contains("rowbridge-fallback"),
                "未初始化时应回退到临时目录: {p:?}"
            );
        }

        let dir = std::env::temp_dir().join(format!("rb-store-test-{}", std::process::id()));
        let db = dir.join("t.db");
        let _ = std::fs::remove_dir_all(&dir);
        init_at(db.clone()).expect("init");

        let now = 1_700_000_000_000i64;
        record_task_start(
            "t1",
            "127.0.0.1:3306/db_a",
            "127.0.0.1:3307/db_b",
            "running",
            now,
        )
        .expect("start");

        let prog = vec![StoreTableProgress {
            table: "orders".into(),
            target_table: "orders".into(),
            planned: 500,
            rows: 120,
            cursor: "120".into(),
            rps: 800.0,
            status: "running".into(),
            error: None,
            shards: Vec::new(),
        }];
        let prog_json = serde_json::to_string(&prog).unwrap();
        record_task_start_meta(&TaskStartMeta {
            id: "mcp_task_1700000000_1",
            src: "127.0.0.1:3306/db_a",
            dst: "127.0.0.1:3307/db_b",
            src_name: "生产只读",
            dst_name: "AI服务5.7",
            status: "running",
            started_at: now + 10,
            trigger_source: "mcp",
            pid: Some(999_999),
            progress_json: Some(&prog_json),
            resume_config_json: None,
        })
        .expect("start mcp");

        // 跨进程控制指令收发
        send_control_cmd("mcp_task_1700000000_1", "pause").expect("send pause");
        assert_eq!(
            take_control_cmd("mcp_task_1700000000_1").expect("take"),
            Some("pause".to_string())
        );
        assert_eq!(
            take_control_cmd("mcp_task_1700000000_1").expect("take empty"),
            None
        );

        record_task_progress_snapshot(
            "mcp_task_1700000000_1",
            "running",
            120,
            0,
            0,
            50,
            Some(&prog_json),
            now + 15,
        )
        .expect("progress");
        append_log("t1", now, "info", Some("tbl"), "表 tbl 同步完成").expect("log");
        append_log("t1", now + 1, "error", None, "任务失败：x").expect("log2");
        record_task_finish("t1", "done", 42, 1, 0, 100, now + 2, None).expect("finish");

        // 僵尸任务回收（PID 999999 不存在，应被标为 interrupted）
        let reaped = reconcile_stale_tasks(now + 60_000, 15_000).expect("reconcile");
        assert_eq!(reaped, 1);

        let tasks = recent_tasks(10).expect("recent");
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0].id, "mcp_task_1700000000_1");
        assert_eq!(tasks[0].trigger_source, "mcp");
        assert_eq!(tasks[0].src_name, "生产只读");
        assert_eq!(tasks[0].dst_name, "AI服务5.7");
        assert_eq!(tasks[0].status, "interrupted");
        assert_eq!(tasks[0].parsed_progress(), prog);

        let t = &tasks[1];
        assert_eq!(t.id, "t1");
        assert_eq!(t.trigger_source, "ui");
        assert_eq!(t.status, "done");
        assert_eq!(t.total_rows, 42);

        let logs = task_logs("t1", 10).expect("logs");
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0].message, "表 tbl 同步完成");
        assert_eq!(logs[1].level, "error");

        remove_task("t1").expect("remove");
        remove_task("mcp_task_1700000000_1").expect("remove mcp");
        assert!(recent_tasks(10).expect("recent2").is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrates_legacy_tasks_table_without_new_columns() {
        let dir = std::env::temp_dir().join(format!(
            "rb-store-migrate-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("legacy.db");
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE tasks (
                id TEXT PRIMARY KEY,
                src TEXT NOT NULL,
                dst TEXT NOT NULL,
                status TEXT NOT NULL,
                total_rows INTEGER NOT NULL DEFAULT 0,
                succeeded INTEGER NOT NULL DEFAULT 0,
                failed INTEGER NOT NULL DEFAULT 0,
                elapsed_ms INTEGER NOT NULL DEFAULT 0,
                started_at INTEGER NOT NULL,
                finished_at INTEGER,
                error TEXT
            );
            INSERT INTO tasks (id, src, dst, status, started_at) VALUES ('task_old', 'a/s', 'b/d', 'done', 1);
            INSERT INTO tasks (id, src, dst, status, started_at) VALUES ('mcp_task_old', 'a/s', 'b/d', 'done', 2);",
        )
        .unwrap();

        ensure_tasks_columns(&conn).expect("migrate");
        ensure_tasks_columns(&conn).expect("migrate twice");

        let mut stmt = conn
            .prepare("SELECT id, trigger_source, src_name, progress_json, pid FROM tasks ORDER BY started_at ASC")
            .unwrap();
        let rows: Vec<(String, String)> = stmt
            .query_map([], |r| {
                let id: String = r.get(0)?;
                let raw: Option<String> = r.get(1)?;
                Ok((id.clone(), normalize_trigger_source(raw.as_deref(), &id)))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            rows,
            vec![
                ("task_old".into(), "ui".into()),
                ("mcp_task_old".into(), "mcp".into()),
            ]
        );
        assert!(is_pid_alive(std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
