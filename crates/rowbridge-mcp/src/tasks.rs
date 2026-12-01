//! 同步任务管理器：负责 MCP 进程内的异步/后台任务调度、实时进度聚合、
//! 暂停/恢复/取消控制，以及与 `~/.RowBridge/rowbridge.db` 的历史记录互通。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rowbridge_core::config::TaskConfig;
use rowbridge_core::engine::{self, Event, EventSink, PauseController, TaskReport};
use rowbridge_core::preflight::PreflightReport;
use rowbridge_core::store;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

use crate::protocol::JsonRpcNotification;

const MAX_IN_MEMORY_LOGS: usize = 500;
const MAX_FINISHED_TASKS_IN_MEMORY: usize = 100;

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

#[derive(Debug, Clone, Serialize)]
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

#[derive(Debug, Clone, Serialize)]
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
        matches!(self.status.as_str(), "done" | "cancelled" | "failed")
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
                        s.percent = 1.0;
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

    /// 创建并启动一个后台同步任务。
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_sync(
        &self,
        cfg: TaskConfig,
        report: PreflightReport,
        source_label: String,
        target_label: String,
        source_endpoint: String,
        target_endpoint: String,
        source_schema: String,
        target_schema: String,
        progress: Option<ProgressReporter>,
    ) -> Arc<ManagedTask> {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let started_at_ms = now_ms();
        let task_id = format!("mcp_task_{}_{}", started_at_ms / 1000, seq);

        let total_planned_rows: u64 = report.tables.iter().map(|t| t.planned_rows).sum();
        let tables: Vec<TableProgressSnapshot> = report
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
            .collect();

        let cancel = CancellationToken::new();
        let pause = PauseController::new();
        let managed = Arc::new(ManagedTask {
            id: task_id.clone(),
            source: source_label,
            target: target_label,
            source_schema: source_schema.clone(),
            target_schema: target_schema.clone(),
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

        {
            let mut map = self.tasks.lock().unwrap();
            map.insert(task_id.clone(), Arc::clone(&managed));
            prune_finished_tasks(&mut map);
        }

        let store_src = format!("{source_endpoint}/{source_schema}");
        let store_dst = format!("{target_endpoint}/{target_schema}");
        let _ = store::record_task_start_with_source(
            &task_id,
            &store_src,
            &store_dst,
            "running",
            started_at_ms,
            "mcp",
        );

        let task_handle = Arc::clone(&managed);
        tokio::spawn(async move {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let sink = EventSink::new(tx);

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
                    let (status, synced, planned, done_tables, failed_tables, summary_msg) = {
                        let mut st = consumer_task.state.write().unwrap();
                        st.apply_event(&consumer_task.id, &ev);
                        let done_tables = st.tables.iter().filter(|t| t.status == "done").count();
                        let failed_tables =
                            st.tables.iter().filter(|t| t.status == "failed").count();
                        let total_tables = st.tables.len();
                        let synced = st.synced_rows();
                        let planned = st.total_planned_rows;
                        let msg = format!(
                            "已同步 {synced} 行（已完成 {done_tables}/{total_tables} 表）"
                        );
                        (
                            st.status.clone(),
                            synced,
                            planned,
                            done_tables,
                            failed_tables,
                            msg,
                        )
                    };

                    // 节流刷新 SQLite 进度，供开着的 RowBridge.app「进行中」页面实时展示 MCP 任务进度
                    if !is_batch || last_store_flush.elapsed() >= Duration::from_millis(500) {
                        last_store_flush = Instant::now();
                        let elapsed = consumer_task.started_instant.elapsed().as_millis() as u64;
                        let _ = store::record_task_progress(
                            &consumer_task.id,
                            &status,
                            synced,
                            done_tables,
                            failed_tables,
                            elapsed,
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

            let finished_at_ms = now_ms();
            let elapsed_ms = task_handle.started_instant.elapsed().as_millis() as u64;

            let (final_status, total_rows, succeeded, failed, err_msg) = {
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
                        st.report = Some(r);
                        (status.to_string(), total_rows, succeeded, failed, err)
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
                        st.push_log(finished_at_ms, "error", None, format!("任务异常中止: {err_str}"));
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
                        (status.to_string(), synced, succeeded, failed, Some(err_str))
                    }
                }
            };

            let _ = store::record_task_finish(
                &task_handle.id,
                &final_status,
                total_rows,
                succeeded,
                failed,
                elapsed_ms,
                finished_at_ms,
                err_msg.as_deref(),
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

    /// 列出进程内任务 + SQLite 历史任务（去重、按开始时间倒序）。
    pub fn list_tasks(&self, limit: usize) -> Vec<TaskListItem> {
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
                items.push(TaskListItem {
                    task_id: r.id,
                    trigger_source: r.trigger_source,
                    status: r.status,
                    source: r.src,
                    target: r.dst,
                    total_rows: r.total_rows,
                    succeeded: r.succeeded,
                    failed: r.failed,
                    elapsed_ms: r.elapsed_ms,
                    started_at: r.started_at,
                    finished_at: r.finished_at,
                    error: r.error,
                    live: false,
                });
            }
        }

        items.sort_by_key(|a| std::cmp::Reverse(a.started_at));
        items.truncate(limit);
        items
    }

    /// 查询单个任务详情：优先查进程内实时状态，找不到则回退查 SQLite 历史。
    pub fn get_task(
        &self,
        task_id: &str,
        include_logs: bool,
        log_limit: usize,
    ) -> Result<TaskSnapshot, String> {
        if let Some(t) = self.tasks.lock().unwrap().get(task_id).cloned() {
            return Ok(t.snapshot(include_logs, log_limit));
        }

        let limit = log_limit.clamp(1, MAX_IN_MEMORY_LOGS);
        let history = store::recent_tasks(200)
            .map_err(|e| format!("未找到运行中任务 '{task_id}'，且查询历史库失败: {e}"))?;
        let found = history
            .into_iter()
            .find(|r| r.id == task_id)
            .ok_or_else(|| format!("未找到任务 '{task_id}'"))?;

        let (src_ep, src_schema) = split_store_endpoint(&found.src);
        let (dst_ep, dst_schema) = split_store_endpoint(&found.dst);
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

        Ok(TaskSnapshot {
            task_id: found.id,
            trigger_source: found.trigger_source,
            status: found.status,
            source: src_ep.to_string(),
            target: dst_ep.to_string(),
            source_schema: src_schema.to_string(),
            target_schema: dst_schema.to_string(),
            started_at: found.started_at,
            finished_at: found.finished_at,
            total_planned_rows: found.total_rows,
            synced_rows: found.total_rows,
            elapsed_ms: found.elapsed_ms,
            live: false,
            error: found.error,
            tables: Vec::new(),
            report: None,
            logs,
        })
    }

    /// 控制运行中的任务：pause / resume / cancel。
    pub fn control_task(&self, task_id: &str, action: &str) -> Result<TaskSnapshot, String> {
        let task = self
            .tasks
            .lock()
            .unwrap()
            .get(task_id)
            .cloned()
            .ok_or_else(|| format!("任务 '{task_id}' 不在当前 MCP 会话中，无法执行控制操作"))?;

        let ts = now_ms();
        {
            let mut st = task.state.write().unwrap();
            if st.is_terminal() {
                return Err(format!(
                    "任务 '{task_id}' 已处于终态 ({})，无法执行 {action}",
                    st.status
                ));
            }
            match action {
                "pause" => {
                    task.pause.pause();
                    st.status = "paused".into();
                    let msg = "已通过 MCP 暂停任务".to_string();
                    st.push_log(ts, "info", None, msg.clone());
                    let _ = store::append_log(task_id, ts, "info", None, &msg);
                    let synced = st.synced_rows();
                    let done = st.tables.iter().filter(|t| t.status == "done").count();
                    let failed = st.tables.iter().filter(|t| t.status == "failed").count();
                    let elapsed = task.started_instant.elapsed().as_millis() as u64;
                    let _ = store::record_task_progress(
                        task_id, "paused", synced, done, failed, elapsed,
                    );
                }
                "resume" => {
                    task.pause.resume();
                    st.status = "running".into();
                    let msg = "已通过 MCP 恢复任务".to_string();
                    st.push_log(ts, "info", None, msg.clone());
                    let _ = store::append_log(task_id, ts, "info", None, &msg);
                    let synced = st.synced_rows();
                    let done = st.tables.iter().filter(|t| t.status == "done").count();
                    let failed = st.tables.iter().filter(|t| t.status == "failed").count();
                    let elapsed = task.started_instant.elapsed().as_millis() as u64;
                    let _ = store::record_task_progress(
                        task_id, "running", synced, done, failed, elapsed,
                    );
                }
                "cancel" => {
                    task.cancel.cancel();
                    // 如果处于暂停状态，必须先唤醒 pause 才能及时观察到 cancel
                    task.pause.resume();
                    let msg = "已通过 MCP 请求取消任务".to_string();
                    st.push_log(ts, "warn", None, msg.clone());
                    let _ = store::append_log(task_id, ts, "warn", None, &msg);
                }
                other => {
                    return Err(format!(
                        "不支持的操作 '{other}'，可选值: pause, resume, cancel"
                    ));
                }
            }
        }

        Ok(task.snapshot(true, 20))
    }

    /// 进程退出前取消全部活跃任务（优雅停机）。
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
