//! 同步任务管理器：负责 MCP 进程内同步/后台任务调度、独立脱离会话（detach）子进程任务、
//! 逐表/分片实时进度落库、跨进程暂停/恢复/取消指令消费，以及僵尸任务自动回收。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rowbridge_core::config::TaskConfig;
use rowbridge_core::connections;
use rowbridge_core::engine::{self, Event, EventSink, PauseController, TaskReport};
use rowbridge_core::preflight::PreflightReport;
use rowbridge_core::store::{
    self, ResumeTaskConfig, StoreShardProgress, StoreTableProgress, TaskStartMeta,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

use crate::protocol::JsonRpcNotification;

const MAX_IN_MEMORY_LOGS: usize = 500;
const MAX_FINISHED_TASKS_IN_MEMORY: usize = 100;
const STALE_HEARTBEAT_TIMEOUT_MS: i64 = 20_000;

/// 当前毫秒时间戳（与 GPUI 版写入 SQLite 的格式保持一致）。
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

/// 绑定到单次 `tools/call` 的 MCP 进度上报上下文。
/// 当该次调用返回（完成或转后台）后，Drop Guard 会把 `active` 置为 false，
/// 确保不会在响应发出后继续向已结束的 `progressToken` 发送通知。
#[derive(Clone)]
pub struct ProgressReporter {
    token: Value,
    tx: mpsc::UnboundedSender<JsonRpcNotification>,
    active: Arc<AtomicBool>,
}

pub struct ProgressGuard {
    active: Arc<AtomicBool>,
}

impl Drop for ProgressGuard {
    fn drop(&mut self) {
        self.active.store(false, Ordering::SeqCst);
    }
}

impl ProgressReporter {
    pub fn new(token: Value, tx: mpsc::UnboundedSender<JsonRpcNotification>) -> (Self, ProgressGuard) {
        let active = Arc::new(AtomicBool::new(true));
        (
            Self {
                token,
                tx,
                active: Arc::clone(&active),
            },
            ProgressGuard { active },
        )
    }

    pub fn send(&self, progress: f64, total: Option<f64>, message: impl Into<String>) {
        if !self.active.load(Ordering::SeqCst) {
            return;
        }
        let _ = self.tx.send(JsonRpcNotification::progress(
            self.token.clone(),
            progress,
            total,
            Some(message.into()),
        ));
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShardProgressSnapshot {
    pub index: usize,
    pub total: usize,
    pub range: String,
    pub rows: u64,
    pub cursor: String,
    pub rows_per_sec: f64,
    pub percent: f32,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableProgressSnapshot {
    pub table: String,
    pub target_table: String,
    pub planned_rows: u64,
    pub rows: u64,
    pub cursor: String,
    pub rows_per_sec: f64,
    pub status: String,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub shards: Vec<ShardProgressSnapshot>,
}

impl TableProgressSnapshot {
    fn to_store(&self) -> StoreTableProgress {
        StoreTableProgress {
            table: self.table.clone(),
            target_table: self.target_table.clone(),
            planned: self.planned_rows,
            rows: self.rows,
            cursor: self.cursor.clone(),
            rps: self.rows_per_sec,
            status: self.status.clone(),
            error: self.error.clone(),
            shards: self
                .shards
                .iter()
                .map(|s| StoreShardProgress {
                    index: s.index,
                    total: s.total,
                    range: s.range.clone(),
                    rows: s.rows,
                    cursor: s.cursor.clone(),
                    rps: s.rows_per_sec,
                    percent: s.percent,
                    status: s.status.clone(),
                    error: s.error.clone(),
                })
                .collect(),
        }
    }

    fn from_store(s: StoreTableProgress) -> Self {
        Self {
            table: s.table,
            target_table: s.target_table,
            planned_rows: s.planned,
            rows: s.rows,
            cursor: s.cursor,
            rows_per_sec: s.rps,
            status: s.status,
            elapsed_ms: 0,
            error: s.error,
            shards: s
                .shards
                .into_iter()
                .map(|sp| ShardProgressSnapshot {
                    index: sp.index,
                    total: sp.total,
                    range: sp.range,
                    rows: sp.rows,
                    cursor: sp.cursor,
                    rows_per_sec: sp.rps,
                    percent: sp.percent,
                    status: sp.status,
                    error: sp.error,
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TaskLogSnapshot {
    pub ts: i64,
    pub level: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TaskSnapshot {
    pub task_id: String,
    pub trigger_source: String,
    pub status: String,
    pub source: String,
    pub target: String,
    pub source_schema: String,
    pub target_schema: String,
    pub started_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    pub total_planned_rows: u64,
    pub synced_rows: u64,
    pub elapsed_ms: u64,
    pub live: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tables: Vec<TableProgressSnapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<TaskReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logs: Option<Vec<TaskLogSnapshot>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TaskListItem {
    pub task_id: String,
    pub trigger_source: String,
    pub status: String,
    pub source: String,
    pub target: String,
    pub total_rows: u64,
    pub succeeded: usize,
    pub failed: usize,
    pub elapsed_ms: u64,
    pub started_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub live: bool,
}

/// 启动同步任务所需的完整上下文参数。
pub struct SpawnSyncParams {
    pub cfg: TaskConfig,
    pub report: PreflightReport,
    pub source_id: Option<String>,
    pub target_id: Option<String>,
    pub source_name: String,
    pub target_name: String,
    pub source_label: String,
    pub target_label: String,
    pub source_endpoint: String,
    pub target_endpoint: String,
    pub source_schema: String,
    pub target_schema: String,
    pub progress: Option<ProgressReporter>,
}

/// 传递给脱离会话（`detach: true`）子进程的临时执行规格（0600 权限，读取后立即删除）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetachedTaskSpec {
    pub task_id: String,
    pub started_at_ms: i64,
    pub cfg: TaskConfig,
    pub report: PreflightReport,
    pub source_id: Option<String>,
    pub target_id: Option<String>,
    pub source_name: String,
    pub target_name: String,
    pub source_label: String,
    pub target_label: String,
    pub source_endpoint: String,
    pub target_endpoint: String,
    pub source_schema: String,
    pub target_schema: String,
}

struct TaskRuntimeState {
    status: String,
    finished_at_ms: Option<i64>,
    elapsed_ms: u64,
    total_planned_rows: u64,
    tables: Vec<TableProgressSnapshot>,
    logs: VecDeque<TaskLogSnapshot>,
    report: Option<TaskReport>,
    error: Option<String>,
}

impl TaskRuntimeState {
    fn is_terminal(&self) -> bool {
        matches!(
            self.status.as_str(),
            "done" | "cancelled" | "failed" | "interrupted"
        )
    }

    fn push_log(&mut self, ts: i64, level: &str, table: Option<String>, message: String) {
        if self.logs.len() >= MAX_IN_MEMORY_LOGS {
            self.logs.pop_front();
        }
        self.logs.push_back(TaskLogSnapshot {
            ts,
            level: level.to_string(),
            table,
            message,
        });
    }

    fn find_table_mut(&mut self, name: &str) -> Option<&mut TableProgressSnapshot> {
        self.tables
            .iter_mut()
            .find(|t| t.table == name || t.target_table == name)
    }

    fn synced_rows(&self) -> u64 {
        if let Some(r) = &self.report {
            r.total_rows
        } else {
            self.tables.iter().map(|t| t.rows).sum()
        }
    }

    fn progress_json(&self) -> Option<String> {
        let store_tables: Vec<StoreTableProgress> =
            self.tables.iter().map(TableProgressSnapshot::to_store).collect();
        serde_json::to_string(&store_tables).ok()
    }

    fn apply_event(&mut self, task_id: &str, ev: &Event) {
        let ts = now_ms();
        match ev {
            Event::TaskStarted { tables } => {
                let msg = format!("开始同步 {tables} 张表");
                self.push_log(ts, "info", None, msg.clone());
                let _ = store::append_log(task_id, ts, "info", None, &msg);
            }
            Event::TableStarted {
                table,
                columns,
                needs_create_table,
            } => {
                if let Some(t) = self.find_table_mut(table) {
                    t.status = "running".into();
                }
                let msg = if *needs_create_table {
                    format!("开始同步（共 {columns} 列，需先自动建表）")
                } else {
                    format!("开始同步（共 {columns} 列）")
                };
                self.push_log(ts, "info", Some(table.clone()), msg.clone());
                let _ = store::append_log(task_id, ts, "info", Some(table.as_str()), &msg);
            }
            Event::TableCreated { table, .. } => {
                let msg = format!("已自动创建目标表 {table}");
                self.push_log(ts, "info", Some(table.clone()), msg.clone());
                let _ = store::append_log(task_id, ts, "info", Some(table.as_str()), &msg);
            }
            Event::TableShardsPlanned { table, shards } => {
                if let Some(t) = self.find_table_mut(table) {
                    t.shards = shards
                        .iter()
                        .map(|s| ShardProgressSnapshot {
                            index: s.index,
                            total: s.total,
                            range: s.range.clone(),
                            rows: 0,
                            cursor: String::new(),
                            rows_per_sec: 0.0,
                            percent: 0.0,
                            status: "running".into(),
                            error: None,
                        })
                        .collect();
                }
            }
            Event::ShardBatchDone {
                table,
                shard_index,
                total_rows,
                cursor,
                rows_per_sec,
                percent,
                ..
            } => {
                if let Some(t) = self.find_table_mut(table) {
                    if let Some(s) = t.shards.iter_mut().find(|s| s.index == *shard_index) {
                        s.rows = *total_rows;
                        s.cursor = cursor.clone();
                        s.rows_per_sec = *rows_per_sec;
                        s.percent = *percent;
                        s.status = "running".into();
                    }
                }
            }
            Event::ShardDone {
                table,
                shard_index,
                rows,
                ..
            } => {
                if let Some(t) = self.find_table_mut(table) {
                    if let Some(s) = t.shards.iter_mut().find(|s| s.index == *shard_index) {
                        s.rows = *rows;
                        s.percent = 100.0;
                        s.status = "done".into();
                    }
                }
            }
            Event::ShardFailed {
                table,
                shard_index,
                error,
            } => {
                if let Some(t) = self.find_table_mut(table) {
                    if let Some(s) = t.shards.iter_mut().find(|s| s.index == *shard_index) {
                        s.status = "failed".into();
                        s.error = Some(error.clone());
                    }
                }
                let msg = format!("分片 #{shard_index} 失败: {error}");
                self.push_log(ts, "error", Some(table.clone()), msg.clone());
                let _ = store::append_log(task_id, ts, "error", Some(table.as_str()), &msg);
            }
            Event::BatchDone {
                table,
                total_rows,
                cursor,
                rows_per_sec,
                elapsed_ms,
                ..
            } => {
                if let Some(t) = self.find_table_mut(table) {
                    t.rows = *total_rows;
                    t.cursor = cursor.clone();
                    t.rows_per_sec = *rows_per_sec;
                    t.elapsed_ms = *elapsed_ms;
                    if t.status == "pending" {
                        t.status = "running".into();
                    }
                }
            }
            Event::TableDone {
                table,
                rows,
                elapsed_ms,
            } => {
                if let Some(t) = self.find_table_mut(table) {
                    t.rows = *rows;
                    t.elapsed_ms = *elapsed_ms;
                    t.status = "done".into();
                }
                let msg = format!("完成 {rows} 行 ({elapsed_ms}ms)");
                self.push_log(ts, "info", Some(table.clone()), msg.clone());
                let _ = store::append_log(task_id, ts, "info", Some(table.as_str()), &msg);
            }
            Event::TableFailed { table, error } => {
                if let Some(t) = self.find_table_mut(table) {
                    t.status = "failed".into();
                    t.error = Some(error.clone());
                }
                let msg = format!("失败: {error}");
                self.push_log(ts, "error", Some(table.clone()), msg.clone());
                let _ = store::append_log(task_id, ts, "error", Some(table.as_str()), &msg);
            }
            Event::Warning { table, message } => {
                self.push_log(ts, "warn", table.clone(), message.clone());
                let _ = store::append_log(task_id, ts, "warn", table.as_deref(), message);
            }
            Event::Log {
                table,
                level,
                message,
            } => {
                self.push_log(ts, level, table.clone(), message.clone());
                let _ = store::append_log(task_id, ts, level, table.as_deref(), message);
            }
            Event::TaskDone {
                total_rows,
                succeeded,
                failed,
                elapsed_ms,
            } => {
                let msg = format!(
                    "任务结束：共 {total_rows} 行，成功 {succeeded} 表，失败 {failed} 表，耗时 {elapsed_ms}ms"
                );
                self.push_log(ts, "info", None, msg.clone());
                let _ = store::append_log(task_id, ts, "info", None, &msg);
            }
            Event::Cancelled => {
                let msg = "任务已取消".to_string();
                self.push_log(ts, "warn", None, msg.clone());
                let _ = store::append_log(task_id, ts, "warn", None, &msg);
            }
        }
    }
}

pub struct ManagedTask {
    pub id: String,
    pub source: String,
    pub target: String,
    pub source_schema: String,
    pub target_schema: String,
    pub started_at_ms: i64,
    started_instant: Instant,
    pub cancel: CancellationToken,
    pub pause: PauseController,
    state: RwLock<TaskRuntimeState>,
    done_notify: Notify,
}

impl ManagedTask {
    pub fn is_finished(&self) -> bool {
        self.state.read().unwrap().is_terminal()
    }

    pub async fn wait_until_done(&self) {
        loop {
            let notified = self.done_notify.notified();
            if self.is_finished() {
                return;
            }
            notified.await;
            if self.is_finished() {
                return;
            }
        }
    }

    pub fn snapshot(&self, include_logs: bool, log_limit: usize) -> TaskSnapshot {
        let st = self.state.read().unwrap();
        let elapsed_ms = if st.is_terminal() {
            st.elapsed_ms
        } else {
            self.started_instant.elapsed().as_millis() as u64
        };
        let logs = if include_logs {
            let limit = log_limit.clamp(1, MAX_IN_MEMORY_LOGS);
            let skip = st.logs.len().saturating_sub(limit);
            Some(st.logs.iter().skip(skip).cloned().collect())
        } else {
            None
        };
        TaskSnapshot {
            task_id: self.id.clone(),
            trigger_source: "mcp".into(),
            status: st.status.clone(),
            source: self.source.clone(),
            target: self.target.clone(),
            source_schema: self.source_schema.clone(),
            target_schema: self.target_schema.clone(),
            started_at: self.started_at_ms,
            finished_at: st.finished_at_ms,
            total_planned_rows: st.total_planned_rows,
            synced_rows: st.synced_rows(),
            elapsed_ms,
            live: !st.is_terminal(),
            pid: Some(std::process::id()),
            error: st.error.clone(),
            tables: st.tables.clone(),
            report: st.report.clone(),
            logs,
        }
    }

    fn list_item(&self) -> TaskListItem {
        let st = self.state.read().unwrap();
        let elapsed_ms = if st.is_terminal() {
            st.elapsed_ms
        } else {
            self.started_instant.elapsed().as_millis() as u64
        };
        let (succeeded, failed) = if let Some(r) = &st.report {
            (r.succeeded, r.failed)
        } else {
            (
                st.tables.iter().filter(|t| t.status == "done").count(),
                st.tables.iter().filter(|t| t.status == "failed").count(),
            )
        };
        TaskListItem {
            task_id: self.id.clone(),
            trigger_source: "mcp".into(),
            status: st.status.clone(),
            source: format!("{}/{}", self.source, self.source_schema),
            target: format!("{}/{}", self.target, self.target_schema),
            total_rows: st.synced_rows(),
            succeeded,
            failed,
            elapsed_ms,
            started_at: self.started_at_ms,
            finished_at: st.finished_at_ms,
            error: st.error.clone(),
            live: !st.is_terminal(),
        }
    }

    fn apply_control_action(&self, action: &str, origin_label: &str) -> Result<(), String> {
        let ts = now_ms();
        let mut st = self.state.write().unwrap();
        if st.is_terminal() {
            return Err(format!(
                "任务 '{}' 已处于终态 ({})，无法执行 {action}",
                self.id, st.status
            ));
        }
        match action {
            "pause" => {
                self.pause.pause();
                st.status = "paused".into();
                let msg = format!("已通过 {origin_label} 暂停任务");
                st.push_log(ts, "info", None, msg.clone());
                let _ = store::append_log(&self.id, ts, "info", None, &msg);
                let synced = st.synced_rows();
                let done = st.tables.iter().filter(|t| t.status == "done").count();
                let failed = st.tables.iter().filter(|t| t.status == "failed").count();
                let prog_json = st.progress_json();
                let elapsed = self.started_instant.elapsed().as_millis() as u64;
                let _ = store::record_task_progress_snapshot(
                    &self.id,
                    "paused",
                    synced,
                    done,
                    failed,
                    elapsed,
                    prog_json.as_deref(),
                    ts,
                );
            }
            "resume" => {
                self.pause.resume();
                st.status = "running".into();
                let msg = format!("已通过 {origin_label} 恢复任务");
                st.push_log(ts, "info", None, msg.clone());
                let _ = store::append_log(&self.id, ts, "info", None, &msg);
                let synced = st.synced_rows();
                let done = st.tables.iter().filter(|t| t.status == "done").count();
                let failed = st.tables.iter().filter(|t| t.status == "failed").count();
                let prog_json = st.progress_json();
                let elapsed = self.started_instant.elapsed().as_millis() as u64;
                let _ = store::record_task_progress_snapshot(
                    &self.id,
                    "running",
                    synced,
                    done,
                    failed,
                    elapsed,
                    prog_json.as_deref(),
                    ts,
                );
            }
            "cancel" => {
                self.cancel.cancel();
                self.pause.resume();
                let msg = format!("已通过 {origin_label} 请求取消任务");
                st.push_log(ts, "warn", None, msg.clone());
                let _ = store::append_log(&self.id, ts, "warn", None, &msg);
            }
            other => {
                return Err(format!(
                    "不支持的操作 '{other}'，可选值: pause, resume, cancel"
                ));
            }
        }
        Ok(())
    }
}

/// 进程内 MCP 任务管理器。
#[derive(Default)]
pub struct TaskManager {
    tasks: Mutex<HashMap<String, Arc<ManagedTask>>>,
    seq: AtomicU64,
}

impl TaskManager {
    pub fn new() -> Self {
        Self::default()
    }

    fn next_task_id(&self, started_at_ms: i64) -> String {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        format!("mcp_task_{}_{}", started_at_ms / 1000, seq)
    }

    /// 创建并启动一个本进程托管的后台同步任务。
    pub fn spawn_sync(&self, params: SpawnSyncParams) -> Arc<ManagedTask> {
        let started_at_ms = now_ms();
        let task_id = self.next_task_id(started_at_ms);
        let managed = self.spawn_sync_with_id(task_id, started_at_ms, params);
        {
            let mut map = self.tasks.lock().unwrap();
            map.insert(managed.id.clone(), Arc::clone(&managed));
            prune_finished_tasks(&mut map);
        }
        managed
    }

    /// 创建并启动一个脱离当前 MCP 会话（`detach: true`）的独立子进程同步任务。
    /// 即使 Agent 关闭会话导致 stdio EOF，该任务仍会继续运行并实时同步到 RowBridge.app。
    pub fn spawn_detached_sync(&self, params: SpawnSyncParams) -> Result<(String, u32), String> {
        let started_at_ms = now_ms();
        let task_id = self.next_task_id(started_at_ms);

        let initial_tables = initial_table_snapshots(&params.report);
        let initial_prog_json = serde_json::to_string(
            &initial_tables
                .iter()
                .map(TableProgressSnapshot::to_store)
                .collect::<Vec<_>>(),
        )
        .ok();
        let resume_json = build_resume_json(
            params.source_id.clone(),
            params.target_id.clone(),
            &params.source_schema,
            &params.target_schema,
            &params.cfg,
        );

        let spec = DetachedTaskSpec {
            task_id: task_id.clone(),
            started_at_ms,
            cfg: params.cfg,
            report: params.report,
            source_id: params.source_id,
            target_id: params.target_id,
            source_name: params.source_name.clone(),
            target_name: params.target_name.clone(),
            source_label: params.source_label,
            target_label: params.target_label,
            source_endpoint: params.source_endpoint.clone(),
            target_endpoint: params.target_endpoint.clone(),
            source_schema: params.source_schema.clone(),
            target_schema: params.target_schema.clone(),
        };

        let tmp_dir = connections::config_dir()?.join("tmp");
        std::fs::create_dir_all(&tmp_dir).map_err(|e| format!("创建临时任务目录失败: {e}"))?;
        let spec_path = tmp_dir.join(format!("{task_id}.json"));
        let spec_bytes = serde_json::to_vec(&spec).map_err(|e| format!("序列化任务失败: {e}"))?;
        std::fs::write(&spec_path, spec_bytes).map_err(|e| format!("写入临时任务文件失败: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&spec_path, std::fs::Permissions::from_mode(0o600));
        }

        let exe = std::env::current_exe().map_err(|e| format!("无法定位当前可执行文件: {e}"))?;
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("--run-detached-task")
            .arg(&spec_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            unsafe {
                cmd.pre_exec(|| {
                    extern "C" {
                        fn setsid() -> i32;
                    }
                    let _ = setsid();
                    Ok(())
                });
            }
        }

        let child = cmd.spawn().map_err(|e| {
            let _ = std::fs::remove_file(&spec_path);
            format!("启动独立后台任务子进程失败: {e}")
        })?;
        let child_pid = child.id();

        // 主进程先落一条起始记录（带子进程 PID），保证立即查询 get_sync_task 就能看到。
        let store_src = format!("{}/{}", params.source_endpoint, params.source_schema);
        let store_dst = format!("{}/{}", params.target_endpoint, params.target_schema);
        let _ = store::record_task_start_meta(&TaskStartMeta {
            id: &task_id,
            src: &store_src,
            dst: &store_dst,
            src_name: &params.source_name,
            dst_name: &params.target_name,
            status: "running",
            started_at: started_at_ms,
            trigger_source: "mcp",
            pid: Some(child_pid),
            progress_json: initial_prog_json.as_deref(),
            resume_config_json: resume_json.as_deref(),
        });

        Ok((task_id, child_pid))
    }

    fn spawn_sync_with_id(
        &self,
        task_id: String,
        started_at_ms: i64,
        params: SpawnSyncParams,
    ) -> Arc<ManagedTask> {
        let total_planned_rows: u64 = params.report.tables.iter().map(|t| t.planned_rows).sum();
        let tables = initial_table_snapshots(&params.report);
        let initial_prog_json = serde_json::to_string(
            &tables
                .iter()
                .map(TableProgressSnapshot::to_store)
                .collect::<Vec<_>>(),
        )
        .ok();
        let resume_json = build_resume_json(
            params.source_id,
            params.target_id,
            &params.source_schema,
            &params.target_schema,
            &params.cfg,
        );

        let cancel = CancellationToken::new();
        let pause = PauseController::new();
        let managed = Arc::new(ManagedTask {
            id: task_id.clone(),
            source: params.source_label,
            target: params.target_label,
            source_schema: params.source_schema.clone(),
            target_schema: params.target_schema.clone(),
            started_at_ms,
            started_instant: Instant::now(),
            cancel: cancel.clone(),
            pause: pause.clone(),
            state: RwLock::new(TaskRuntimeState {
                status: "running".into(),
                finished_at_ms: None,
                elapsed_ms: 0,
                total_planned_rows,
                tables,
                logs: VecDeque::new(),
                report: None,
                error: None,
            }),
            done_notify: Notify::new(),
        });

        let store_src = format!("{}/{}", params.source_endpoint, params.source_schema);
        let store_dst = format!("{}/{}", params.target_endpoint, params.target_schema);
        let _ = store::record_task_start_meta(&TaskStartMeta {
            id: &task_id,
            src: &store_src,
            dst: &store_dst,
            src_name: &params.source_name,
            dst_name: &params.target_name,
            status: "running",
            started_at: started_at_ms,
            trigger_source: "mcp",
            pid: Some(std::process::id()),
            progress_json: initial_prog_json.as_deref(),
            resume_config_json: resume_json.as_deref(),
        });

        let task_handle = Arc::clone(&managed);
        let cfg = params.cfg;
        let report = params.report;
        let progress = params.progress;

        tokio::spawn(async move {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let sink = EventSink::new(tx);

            // 1. 跨进程控制指令 & 周期心跳协程（响应来自 RowBridge.app 或其他会话的 pause/resume/cancel）
            let ctrl_task = Arc::clone(&task_handle);
            let ctrl_stop = CancellationToken::new();
            let ctrl_stop_child = ctrl_stop.clone();
            let ctrl_watcher = tokio::spawn(async move {
                let mut tick_count: u32 = 0;
                loop {
                    tokio::select! {
                        _ = ctrl_stop_child.cancelled() => break,
                        _ = tokio::time::sleep(Duration::from_millis(300)) => {}
                    }
                    if ctrl_task.is_finished() {
                        break;
                    }
                    if let Ok(Some(cmd)) = store::take_control_cmd(&ctrl_task.id) {
                        let _ = ctrl_task.apply_control_action(&cmd, "外部控制");
                    }
                    tick_count = tick_count.wrapping_add(1);
                    // 每 ~2.1s 兜底刷新一次心跳，避免暂停期间被误判为僵尸任务
                    if tick_count.is_multiple_of(7) {
                        let (status, synced, done, failed, prog_json) = {
                            let st = ctrl_task.state.read().unwrap();
                            (
                                st.status.clone(),
                                st.synced_rows(),
                                st.tables.iter().filter(|t| t.status == "done").count(),
                                st.tables.iter().filter(|t| t.status == "failed").count(),
                                st.progress_json(),
                            )
                        };
                        let elapsed = ctrl_task.started_instant.elapsed().as_millis() as u64;
                        let _ = store::record_task_progress_snapshot(
                            &ctrl_task.id,
                            &status,
                            synced,
                            done,
                            failed,
                            elapsed,
                            prog_json.as_deref(),
                            now_ms(),
                        );
                    }
                }
            });

            // 2. 引擎事件消费 & 进度落库协程
            let consumer_task = Arc::clone(&task_handle);
            let consumer_progress = progress.clone();
            let consumer = tokio::spawn(async move {
                let mut last_progress_push = Instant::now()
                    .checked_sub(Duration::from_secs(1))
                    .unwrap_or_else(Instant::now);
                let mut last_store_flush = Instant::now()
                    .checked_sub(Duration::from_secs(1))
                    .unwrap_or_else(Instant::now);
                while let Some(ev) = rx.recv().await {
                    let is_batch =
                        matches!(ev, Event::BatchDone { .. } | Event::ShardBatchDone { .. });
                    let (status, synced, planned, done_tables, failed_tables, prog_json, summary_msg) =
                    {
                        let mut st = consumer_task.state.write().unwrap();
                        st.apply_event(&consumer_task.id, &ev);
                        let done_tables = st.tables.iter().filter(|t| t.status == "done").count();
                        let failed_tables =
                            st.tables.iter().filter(|t| t.status == "failed").count();
                        let total_tables = st.tables.len();
                        let synced = st.synced_rows();
                        let planned = st.total_planned_rows;
                        let should_ser = !is_batch
                            || last_store_flush.elapsed() >= Duration::from_millis(500);
                        let prog_json = if should_ser { st.progress_json() } else { None };
                        let msg = format!(
                            "已同步 {synced} 行（已完成 {done_tables}/{total_tables} 表）"
                        );
                        (
                            st.status.clone(),
                            synced,
                            planned,
                            done_tables,
                            failed_tables,
                            prog_json,
                            msg,
                        )
                    };

                    if prog_json.is_some() {
                        last_store_flush = Instant::now();
                        let elapsed = consumer_task.started_instant.elapsed().as_millis() as u64;
                        let _ = store::record_task_progress_snapshot(
                            &consumer_task.id,
                            &status,
                            synced,
                            done_tables,
                            failed_tables,
                            elapsed,
                            prog_json.as_deref(),
                            now_ms(),
                        );
                    }

                    if let Some(reporter) = &consumer_progress {
                        let should_push = !is_batch
                            || last_progress_push.elapsed() >= Duration::from_millis(500);
                        if should_push {
                            last_progress_push = Instant::now();
                            let total = (planned > 0).then_some(planned as f64);
                            reporter.send(synced as f64, total, summary_msg);
                        }
                    }
                }
            });

            let run_result = engine::run_task(cfg, &report, sink, cancel, pause).await;
            let _ = consumer.await;
            ctrl_stop.cancel();
            let _ = ctrl_watcher.await;

            let finished_at_ms = now_ms();
            let elapsed_ms = task_handle.started_instant.elapsed().as_millis() as u64;

            let (final_status, total_rows, succeeded, failed, err_msg, final_prog_json) = {
                let mut st = task_handle.state.write().unwrap();
                st.finished_at_ms = Some(finished_at_ms);
                match run_result {
                    Ok(r) => {
                        let status = if r.cancelled {
                            "cancelled"
                        } else if r.failed > 0 && r.succeeded == 0 {
                            "failed"
                        } else {
                            "done"
                        };
                        let err = if r.failed > 0 {
                            Some(format!("{} 张表同步失败", r.failed))
                        } else {
                            None
                        };
                        st.status = status.to_string();
                        st.elapsed_ms = r.elapsed_ms;
                        st.error = err.clone();
                        for ts in &r.tables {
                            if let Some(t) = st.find_table_mut(&ts.table) {
                                t.rows = ts.rows;
                                t.cursor = ts.cursor.clone();
                                t.elapsed_ms = ts.elapsed_ms;
                                t.status = ts.status.clone();
                                t.error = ts.error.clone();
                            }
                        }
                        let total_rows = r.total_rows;
                        let succeeded = r.succeeded;
                        let failed = r.failed;
                        let prog = st.progress_json();
                        st.report = Some(r);
                        (status.to_string(), total_rows, succeeded, failed, err, prog)
                    }
                    Err(e) => {
                        let status = if task_handle.cancel.is_cancelled() {
                            "cancelled"
                        } else {
                            "failed"
                        };
                        let err_str = e.to_string();
                        st.status = status.to_string();
                        st.elapsed_ms = elapsed_ms;
                        st.error = Some(err_str.clone());
                        st.push_log(
                            finished_at_ms,
                            "error",
                            None,
                            format!("任务异常中止: {err_str}"),
                        );
                        let _ = store::append_log(
                            &task_handle.id,
                            finished_at_ms,
                            "error",
                            None,
                            &format!("任务异常中止: {err_str}"),
                        );
                        let synced = st.synced_rows();
                        let succeeded = st.tables.iter().filter(|t| t.status == "done").count();
                        let failed = st.tables.iter().filter(|t| t.status == "failed").count().max(1);
                        let prog = st.progress_json();
                        (
                            status.to_string(),
                            synced,
                            succeeded,
                            failed,
                            Some(err_str),
                            prog,
                        )
                    }
                }
            };

            let _ = store::record_task_finish_with_progress(
                &task_handle.id,
                &final_status,
                total_rows,
                succeeded,
                failed,
                elapsed_ms,
                finished_at_ms,
                err_msg.as_deref(),
                final_prog_json.as_deref(),
            );

            if let Some(reporter) = &progress {
                let total = (total_planned_rows > 0).then_some(total_planned_rows as f64);
                reporter.send(
                    total_rows as f64,
                    total,
                    format!("任务状态: {final_status}，共 {total_rows} 行"),
                );
            }

            task_handle.done_notify.notify_waiters();
        });

        managed
    }

    /// 列出进程内任务 + SQLite 历史/外部任务（先回收僵尸任务，再去重并按开始时间倒序）。
    pub fn list_tasks(&self, limit: usize) -> Vec<TaskListItem> {
        let _ = store::reconcile_stale_tasks(now_ms(), STALE_HEARTBEAT_TIMEOUT_MS);
        let limit = limit.clamp(1, 100);
        let mut items = Vec::new();
        let mut seen = HashSet::new();

        {
            let map = self.tasks.lock().unwrap();
            for t in map.values() {
                seen.insert(t.id.clone());
                items.push(t.list_item());
            }
        }

        if let Ok(rows) = store::recent_tasks(limit) {
            for r in rows {
                if seen.contains(&r.id) {
                    continue;
                }
                let live = matches!(r.status.as_str(), "running" | "paused");
                items.push(TaskListItem {
                    task_id: r.id,
                    trigger_source: r.trigger_source,
                    status: r.status,
                    source: if r.src_name.is_empty() {
                        r.src
                    } else {
                        format!("{} ({})", r.src_name, r.src)
                    },
                    target: if r.dst_name.is_empty() {
                        r.dst
                    } else {
                        format!("{} ({})", r.dst_name, r.dst)
                    },
                    total_rows: r.total_rows,
                    succeeded: r.succeeded,
                    failed: r.failed,
                    elapsed_ms: r.elapsed_ms,
                    started_at: r.started_at,
                    finished_at: r.finished_at,
                    error: r.error,
                    live,
                });
            }
        }

        items.sort_by_key(|a| std::cmp::Reverse(a.started_at));
        items.truncate(limit);
        items
    }

    /// 查询单个任务详情：优先查进程内实时状态，找不到则查 SQLite（含 detached 活任务与历史记录）。
    pub fn get_task(
        &self,
        task_id: &str,
        include_logs: bool,
        log_limit: usize,
    ) -> Result<TaskSnapshot, String> {
        let _ = store::reconcile_stale_tasks(now_ms(), STALE_HEARTBEAT_TIMEOUT_MS);

        if let Some(t) = self.tasks.lock().unwrap().get(task_id).cloned() {
            return Ok(t.snapshot(include_logs, log_limit));
        }

        let limit = log_limit.clamp(1, MAX_IN_MEMORY_LOGS);
        let found = store::get_task_summary(task_id)
            .map_err(|e| format!("未找到运行中任务 '{task_id}'，且查询历史库失败: {e}"))?
            .ok_or_else(|| format!("未找到任务 '{task_id}'"))?;

        let (src_ep, src_schema) = split_store_endpoint(&found.src);
        let (dst_ep, dst_schema) = split_store_endpoint(&found.dst);
        let tables: Vec<TableProgressSnapshot> = found
            .parsed_progress()
            .into_iter()
            .map(TableProgressSnapshot::from_store)
            .collect();
        let total_planned_rows = if tables.is_empty() {
            found.total_rows
        } else {
            tables.iter().map(|t| t.planned_rows).sum()
        };
        let logs = if include_logs {
            let rows = store::task_logs(&found.id, limit).unwrap_or_default();
            Some(
                rows.into_iter()
                    .map(|l| TaskLogSnapshot {
                        ts: l.ts,
                        level: l.level,
                        table: l.table_name,
                        message: l.message,
                    })
                    .collect(),
            )
        } else {
            None
        };
        let live = matches!(found.status.as_str(), "running" | "paused");

        Ok(TaskSnapshot {
            task_id: found.id,
            trigger_source: found.trigger_source,
            status: found.status,
            source: if found.src_name.is_empty() {
                src_ep.to_string()
            } else {
                format!("{} ({})", found.src_name, src_ep)
            },
            target: if found.dst_name.is_empty() {
                dst_ep.to_string()
            } else {
                format!("{} ({})", found.dst_name, dst_ep)
            },
            source_schema: src_schema.to_string(),
            target_schema: dst_schema.to_string(),
            started_at: found.started_at,
            finished_at: found.finished_at,
            total_planned_rows,
            synced_rows: found.total_rows,
            elapsed_ms: found.elapsed_ms,
            live,
            pid: found.pid,
            error: found.error,
            tables,
            report: None,
            logs,
        })
    }

    /// 控制运行中的任务：pause / resume / cancel。
    /// 支持控制当前进程内任务，也支持通过 SQLite 控制队列跨进程控制 `detach: true` 或其他会话的活跃任务。
    pub fn control_task(&self, task_id: &str, action: &str) -> Result<TaskSnapshot, String> {
        if let Some(task) = self.tasks.lock().unwrap().get(task_id).cloned() {
            task.apply_control_action(action, "MCP")?;
            return Ok(task.snapshot(true, 20));
        }

        // 跨进程控制（如 detached 独立后台子进程或另一会话中的活跃任务）
        let _ = store::reconcile_stale_tasks(now_ms(), STALE_HEARTBEAT_TIMEOUT_MS);
        let summary = store::get_task_summary(task_id)
            .map_err(|e| format!("查询任务失败: {e}"))?
            .ok_or_else(|| format!("未找到任务 '{task_id}'"))?;
        if !matches!(summary.status.as_str(), "running" | "paused") {
            return Err(format!(
                "任务 '{task_id}' 已处于终态 ({})，无法执行 {action}",
                summary.status
            ));
        }
        store::send_control_cmd(task_id, action)?;
        self.get_task(task_id, true, 20)
    }

    /// 进程退出前取消全部本进程托管的活跃任务（不影响 `detach: true` 独立子进程）。
    pub fn cancel_all_running(&self) {
        let map = self.tasks.lock().unwrap();
        for task in map.values() {
            if !task.is_finished() {
                task.cancel.cancel();
                task.pause.resume();
            }
        }
    }
}

/// 独立子进程入口：读取并立即删除 0600 临时规格文件，执行完整同步并落库。
pub async fn run_detached_task_file(spec_path: PathBuf) -> Result<(), String> {
    let raw = std::fs::read_to_string(&spec_path)
        .map_err(|e| format!("读取脱离任务规格文件失败: {e}"))?;
    // 读取后立刻删除临时文件，绝不在磁盘保留连接凭据
    let _ = std::fs::remove_file(&spec_path);

    let spec: DetachedTaskSpec =
        serde_json::from_str(&raw).map_err(|e| format!("解析脱离任务规格失败: {e}"))?;

    let manager = TaskManager::new();
    let managed = manager.spawn_sync_with_id(
        spec.task_id,
        spec.started_at_ms,
        SpawnSyncParams {
            cfg: spec.cfg,
            report: spec.report,
            source_id: spec.source_id,
            target_id: spec.target_id,
            source_name: spec.source_name,
            target_name: spec.target_name,
            source_label: spec.source_label,
            target_label: spec.target_label,
            source_endpoint: spec.source_endpoint,
            target_endpoint: spec.target_endpoint,
            source_schema: spec.source_schema,
            target_schema: spec.target_schema,
            progress: None,
        },
    );
    managed.wait_until_done().await;
    Ok(())
}

fn initial_table_snapshots(report: &PreflightReport) -> Vec<TableProgressSnapshot> {
    report
        .tables
        .iter()
        .map(|t| TableProgressSnapshot {
            table: t.table.clone(),
            target_table: t.target_table.clone(),
            planned_rows: t.planned_rows,
            rows: 0,
            cursor: String::new(),
            rows_per_sec: 0.0,
            status: "pending".into(),
            elapsed_ms: 0,
            error: None,
            shards: Vec::new(),
        })
        .collect()
}

fn build_resume_json(
    src_conn_id: Option<String>,
    dst_conn_id: Option<String>,
    source_schema: &str,
    target_schema: &str,
    cfg: &TaskConfig,
) -> Option<String> {
    // 只有源与目标均引用已保存连接时才落库续跑配置，绝不存储内联明文密码
    if src_conn_id.is_none() || dst_conn_id.is_none() {
        return None;
    }
    let resume = ResumeTaskConfig {
        src_conn_id,
        dst_conn_id,
        source_schema: source_schema.to_string(),
        target_schema: target_schema.to_string(),
        tables: cfg.tables.clone(),
        options: cfg.options.clone(),
    };
    serde_json::to_string(&resume).ok()
}

fn prune_finished_tasks(map: &mut HashMap<String, Arc<ManagedTask>>) {
    let finished: Vec<(String, i64)> = map
        .iter()
        .filter(|(_, t)| t.is_finished())
        .map(|(id, t)| (id.clone(), t.started_at_ms))
        .collect();
    if finished.len() <= MAX_FINISHED_TASKS_IN_MEMORY {
        return;
    }
    let mut sorted = finished;
    sorted.sort_by_key(|(_, ts)| *ts);
    let remove_count = sorted.len() - MAX_FINISHED_TASKS_IN_MEMORY;
    for (id, _) in sorted.into_iter().take(remove_count) {
        map.remove(&id);
    }
}

fn split_store_endpoint(s: &str) -> (&str, &str) {
    match s.rsplit_once('/') {
        Some((ep, schema)) => (ep, schema),
        None => (s, ""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_guard_stops_sending_after_drop() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (reporter, guard) = ProgressReporter::new(serde_json::json!("tok-1"), tx);
        reporter.send(10.0, Some(100.0), "step 1");
        assert!(rx.try_recv().is_ok());

        drop(guard);
        reporter.send(20.0, Some(100.0), "step 2");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn split_store_endpoint_parses_host_and_schema() {
        assert_eq!(
            split_store_endpoint("127.0.0.1:3307/orders_db"),
            ("127.0.0.1:3307", "orders_db")
        );
        assert_eq!(split_store_endpoint("plain"), ("plain", ""));
    }
}
