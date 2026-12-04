//! RowBridge 命令行入口（适用于 macOS / Linux 服务器本机与 Docker 无界面环境）。
//!
//! 支持：
//! - 数据源管理：`connections [list|add|edit|set-readonly|remove|test]`
//! - 库表探测与结构对比：`schemas` / `tables` / `describe` / `diff` / `schema`
//! - 分批同步与核验：`sync`（支持 `--config` 声明式任务文件、`--detach` 脱离 SSH 后台跑、限速与抽样）、`verify`
//! - 跨进程任务管控：`tasks [list|show|pause|resume|cancel|resume-run]`（与 `rowbridge-mcp` / GUI 共用 `rowbridge.db`）
//! - `--json` 全局结构化输出，便于脚本、crontab、systemd timer 与 AI Agent 调用。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::{Parser, Subcommand};
use rowbridge_core::config::{
    ConnConfig, CursorStart, TableTaskConfig, TaskConfig, TaskOptions, WriteMode,
};
use rowbridge_core::connections::{self, SavedConnection};
use rowbridge_core::engine::{self, Event, EventSink, PauseController};
use rowbridge_core::introspect;
use rowbridge_core::pk_range::{self, LocatePkRangeRequest};
use rowbridge_core::preflight::{self, PreflightReport};
use rowbridge_core::schema_diff::{self, DiffOptions, DiffTableSpec};
use rowbridge_core::store::{
    self, ResumeTaskConfig, StoreShardProgress, StoreTableProgress, TaskStartMeta,
};
use rowbridge_core::verify::{self, VerifyTableSpec};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

const STALE_HEARTBEAT_TIMEOUT_MS: i64 = 20_000;

#[derive(Parser, Debug)]
#[command(
    name = "rowbridge-cli",
    version,
    about = "RowBridge MySQL 数据同步引擎 CLI（支持 Linux 服务器、Docker 与跨进程任务管控）"
)]
struct Cli {
    /// 机器友好的纯 JSON 输出（适合 Agent 或脚本调用）
    #[arg(long, global = true)]
    json: bool,

    /// 自定义数据与配置目录（等价于设置 ROWBRIDGE_DATA_DIR，默认 ~/.RowBridge）
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,

    /// 内部保留参数：供 `sync --detach` 脱离进程组后执行同步规格文件
    #[arg(long, hide = true)]
    run_detached_task: Option<PathBuf>,

    /// 已保存的源数据源名称或 ID（优先于 --src-host 等）
    #[arg(long)]
    src_conn: Option<String>,
    #[arg(long, default_value = "127.0.0.1")]
    src_host: String,
    #[arg(long, default_value_t = 3306)]
    src_port: u16,
    #[arg(long, default_value = "root")]
    src_user: String,
    #[arg(long, default_value = "")]
    src_pass: String,
    /// 从指定环境变量读取源库密码（避免明文出现在命令行历史与 ps 中）
    #[arg(long)]
    src_pass_env: Option<String>,
    #[arg(long)]
    src_tls: bool,

    /// 已保存的目标数据源名称或 ID（优先于 --dst-host 等）
    #[arg(long)]
    dst_conn: Option<String>,
    #[arg(long, default_value = "127.0.0.1")]
    dst_host: String,
    #[arg(long, default_value_t = 3306)]
    dst_port: u16,
    #[arg(long, default_value = "root")]
    dst_user: String,
    #[arg(long, default_value = "")]
    dst_pass: String,
    /// 从指定环境变量读取目标库密码（避免明文出现在命令行历史与 ps 中）
    #[arg(long)]
    dst_pass_env: Option<String>,
    #[arg(long)]
    dst_tls: bool,

    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// 管理已保存的数据源（省略子命令时默认 list）
    Connections {
        #[command(subcommand)]
        action: Option<ConnAction>,
    },
    /// 查看与跨进程控制同步任务（含 CLI / MCP / GUI 共用的 rowbridge.db 任务）
    Tasks {
        #[command(subcommand)]
        action: Option<TaskAction>,
    },
    /// 列出源连接上的库
    Schemas,
    /// 列出某个库的表
    Tables {
        #[arg(long)]
        schema: String,
    },
    /// 查看表结构
    Describe {
        #[arg(long)]
        schema: String,
        #[arg(long)]
        table: String,
    },
    /// 低成本走索引定位表的最小/最大主键 ID（执行前自动 EXPLAIN，默认拦截全表/全索引扫描）
    LocatePk {
        #[arg(long)]
        schema: String,
        #[arg(long)]
        table: String,
        /// 可选 SQL WHERE 条件表达式（不含 WHERE，如 `created_at >= '2026-11-01' AND created_at < '2026-11-08'`）
        #[arg(long)]
        filter: Option<String>,
        /// 可选强制指定索引名（FORCE INDEX）
        #[arg(long)]
        index_hint: Option<String>,
        /// EXPLAIN 预估扫描行数安全上限（默认 500000）
        #[arg(long)]
        max_explain_rows: Option<u64>,
        /// 放行全表/全索引扫描（仅限已确认的小表）
        #[arg(long)]
        allow_full_scan: bool,
        /// 仅执行 EXPLAIN 与索引诊断，不查实际数据
        #[arg(long)]
        dry_run: bool,
        /// 单句查询超时毫秒数（默认 8000，上限 30000）
        #[arg(long)]
        timeout_ms: Option<u64>,
    },
    /// 仅同步表结构（自动建库、建表、补齐新增列，不搬运数据）
    Schema {
        #[arg(long)]
        from: String,
        /// 目标库名（可选，默认与 --from 同名）
        #[arg(long)]
        to: Option<String>,
        #[arg(long = "table", required = true)]
        tables: Vec<String>,
    },
    /// 预检 + 同步（支持命令行参数或 `--config job.json` 声明式任务文件）
    Sync {
        /// 声明式 JSON 任务配置文件路径（适合 crontab / systemd 定时任务）
        #[arg(long)]
        config: Option<PathBuf>,
        /// 源数据库名（未使用 --config 时必填）
        #[arg(long)]
        from: Option<String>,
        /// 目标数据库名（可选，默认与 --from 同名）
        #[arg(long)]
        to: Option<String>,
        /// 要同步的表名（可重复传入；未使用 --config 时必填）
        #[arg(long = "table")]
        tables: Vec<String>,
        #[arg(long)]
        batch: Option<usize>,
        #[arg(long)]
        parallel: Option<usize>,
        /// 单表主键分片并行线程数（默认 1，即单线程）
        #[arg(long)]
        table_parallel: Option<usize>,
        /// 游标起点: full | resume
        #[arg(long)]
        cursor: Option<String>,
        /// 写入模式: upsert | insert-ignore
        #[arg(long)]
        write_mode: Option<String>,
        /// 同步前清空目标表已有数据 (TRUNCATE TABLE)
        #[arg(long)]
        truncate: bool,
        #[arg(long)]
        end_id: Option<String>,
        /// 自定义起始 id（闭区间起点，填了自动切到自定义游标）
        #[arg(long)]
        start_id: Option<String>,
        /// 附加字段过滤条件（SQL WHERE 表达式，如 `status = 1 AND deleted_at IS NULL`）
        #[arg(long)]
        filter: Option<String>,
        /// 快捷抽样：仅同步按主键倒序的最新 N 条记录
        #[arg(long)]
        latest_rows: Option<u64>,
        /// 生产保护限速：每表吞吐上限（行/秒）
        #[arg(long)]
        max_rows_per_sec: Option<u64>,
        /// 生产保护限速：每批写入后休眠毫秒数
        #[arg(long)]
        batch_delay_ms: Option<u64>,
        #[arg(long)]
        dry_run: bool,
        /// 脱离当前终端/SSH 会话在独立后台进程运行，立即返回 task_id
        #[arg(long)]
        detach: bool,
        #[arg(long)]
        no_adaptive: bool,
        #[arg(long)]
        disable_foreign_key_checks: bool,
        #[arg(long)]
        relax_sql_mode: bool,
    },
    /// 同步后只读一致性验收（比对行数、MIN/MAX 主键与头尾抽样行）
    Verify {
        #[arg(long)]
        from: String,
        /// 目标库名（可选，默认与 --from 同名）
        #[arg(long)]
        to: Option<String>,
        #[arg(long = "table", required = true)]
        tables: Vec<String>,
        #[arg(long)]
        start_id: Option<String>,
        #[arg(long)]
        end_id: Option<String>,
        #[arg(long)]
        filter: Option<String>,
        #[arg(long, default_value_t = 20)]
        sample_size: usize,
    },
    /// 只读深度对比源库与目标库的表结构差异（列类型/可空/默认值/索引/触发器与建议 DDL）
    Diff {
        #[arg(long)]
        from: String,
        /// 目标库名（可选，默认与 --from 同名）
        #[arg(long)]
        to: Option<String>,
        /// 指定要对比的表（可多次传入；省略时对比源库全部非视图表）
        #[arg(long = "table")]
        tables: Vec<String>,
        /// 忽略列级 collation 差异
        #[arg(long)]
        ignore_collation: bool,
        /// 不生成建议建表/补列 DDL
        #[arg(long)]
        no_ddl: bool,
        /// 存在任何结构差异时以非零退出码返回（适合 CI 脚本）
        #[arg(long)]
        fail_on_diff: bool,
    },
}

#[derive(Subcommand, Debug)]
enum ConnAction {
    /// 列出所有已保存的数据源（脱敏，不输出密码）
    List,
    /// 新增已保存的数据源
    Add {
        /// 可选自定义 ID（省略时自动生成）
        #[arg(long)]
        id: Option<String>,
        /// 展示名称（如「生产只读」「AI服务5.7」）
        #[arg(long)]
        name: String,
        #[arg(long)]
        host: String,
        #[arg(long, default_value_t = 3306)]
        port: u16,
        #[arg(long)]
        user: String,
        /// 明文密码（推荐优先使用 --pass-env 或 --pass-stdin）
        #[arg(long)]
        pass: Option<String>,
        /// 从指定环境变量读取密码
        #[arg(long)]
        pass_env: Option<String>,
        /// 从标准输入读取密码（去掉首尾换行）
        #[arg(long)]
        pass_stdin: bool,
        #[arg(long)]
        tls: bool,
        /// 开启只读保护（代码层硬拦截写入）
        #[arg(long)]
        readonly: bool,
        #[arg(long)]
        last_schema: Option<String>,
    },
    /// 原地修改已保存的数据源（保留原 ID）
    Edit {
        /// 要修改的数据源 ID 或名称
        target: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        port: Option<u16>,
        #[arg(long)]
        user: Option<String>,
        #[arg(long)]
        pass: Option<String>,
        #[arg(long)]
        pass_env: Option<String>,
        #[arg(long)]
        pass_stdin: bool,
        #[arg(long)]
        tls: Option<bool>,
        #[arg(long)]
        readonly: Option<bool>,
        #[arg(long)]
        last_schema: Option<String>,
    },
    /// 快捷开关指定数据源的只读保护状态
    SetReadonly {
        /// 数据源 ID 或名称
        target: String,
        /// true 开启只读保护 / false 解除只读保护
        #[arg(action = clap::ArgAction::Set)]
        readonly: bool,
    },
    /// 删除已保存的数据源
    Remove {
        /// 数据源 ID 或名称
        target: String,
    },
    /// 测试已保存数据源的连通性
    Test {
        /// 数据源 ID 或名称
        target: String,
    },
}

#[derive(Subcommand, Debug)]
enum TaskAction {
    /// 列出近期任务（自动检测异常退出的僵尸进程并标为 interrupted）
    List {
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// 按状态过滤（running / paused / done / failed / cancelled / interrupted）
        #[arg(long)]
        status: Option<String>,
    },
    /// 查看单个任务的逐表/分片实时进度与日志
    Show {
        task_id: String,
        #[arg(long, default_value_t = 50)]
        logs: usize,
    },
    /// 向运行中的外部/后台任务下发暂停指令
    Pause { task_id: String },
    /// 向已暂停的外部/后台任务下发继续指令
    Resume { task_id: String },
    /// 向活跃的外部/后台任务下发取消指令
    Cancel { task_id: String },
    /// 对已中断/已取消/失败的任务发起一键断点续跑（强制 Resume 且禁用 TRUNCATE）
    ResumeRun {
        task_id: String,
        /// 脱离当前终端在后台继续跑
        #[arg(long)]
        detach: bool,
    },
}

/// 声明式同步任务文件格式（`rowbridge-cli sync --config job.json`）。
#[derive(Debug, Clone, Deserialize)]
struct CliJobConfig {
    /// 已保存的源数据源名称或 ID（省略时回退 CLI `--src-*` 参数）
    #[serde(default)]
    source: Option<String>,
    /// 已保存的目标数据源名称或 ID（省略时回退 CLI `--dst-*` 参数）
    #[serde(default)]
    target: Option<String>,
    source_schema: String,
    #[serde(default)]
    target_schema: Option<String>,
    tables: Vec<JobTableInput>,
    #[serde(default)]
    options: Option<JobOptionsInput>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum JobTableInput {
    Name(String),
    Spec(JobTableSpec),
}

#[derive(Debug, Clone, Deserialize)]
struct JobTableSpec {
    table: String,
    #[serde(default)]
    dst_table: Option<String>,
    #[serde(default)]
    columns: Vec<String>,
    #[serde(default)]
    cursor_start: Option<CursorStart>,
    #[serde(default)]
    start_id: Option<String>,
    #[serde(default)]
    end_id: Option<String>,
    #[serde(default)]
    truncate_target: Option<bool>,
    #[serde(default)]
    create_table: Option<bool>,
    #[serde(default)]
    strip_foreign_keys: Option<bool>,
    #[serde(default)]
    strip_auto_increment: Option<bool>,
    #[serde(default)]
    map_collation: Option<bool>,
    #[serde(default)]
    compat_57_ddl: Option<bool>,
    #[serde(default)]
    continue_on_error: Option<bool>,
    #[serde(default)]
    filter: Option<String>,
    #[serde(default)]
    table_parallelism: Option<usize>,
    #[serde(default)]
    latest_rows: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct JobOptionsInput {
    parallelism: Option<usize>,
    table_parallelism: Option<usize>,
    batch_size: Option<usize>,
    max_batch_size: Option<usize>,
    adaptive_batch: Option<bool>,
    cursor_start: Option<CursorStart>,
    write_mode: Option<WriteMode>,
    start_id: Option<String>,
    end_id: Option<String>,
    create_table: Option<bool>,
    create_database: Option<bool>,
    strip_foreign_keys: Option<bool>,
    strip_auto_increment: Option<bool>,
    map_collation: Option<bool>,
    compat_57_ddl: Option<bool>,
    add_missing_columns: Option<bool>,
    disable_foreign_key_checks: Option<bool>,
    truncate_target: Option<bool>,
    relax_sql_mode: Option<bool>,
    continue_on_error: Option<bool>,
    max_retries: Option<u32>,
    latest_rows: Option<u64>,
    max_rows_per_sec: Option<u64>,
    batch_delay_ms: Option<u64>,
}

/// 传递给 `--run-detached-task` 独立子进程的临时任务规格（0600 权限，读取后立即删除）。
#[derive(Debug, Serialize, Deserialize)]
struct DetachedCliSpec {
    task_id: String,
    started_at_ms: i64,
    src_saved_id: Option<String>,
    dst_saved_id: Option<String>,
    src_name: String,
    dst_name: String,
    from_schema: String,
    to_schema: String,
    cfg: TaskConfig,
    report: PreflightReport,
}

fn conn(
    host: &str,
    port: u16,
    user: &str,
    pass: &str,
    schema: Option<String>,
    use_tls: bool,
) -> ConnConfig {
    ConnConfig {
        host: host.to_string(),
        port,
        username: user.to_string(),
        password: pass.to_string(),
        schema,
        use_tls,
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

fn resolve_secret(
    direct: Option<String>,
    env_name: Option<String>,
    from_stdin: bool,
) -> Result<Option<String>, Box<dyn std::error::Error>> {
    if let Some(var) = env_name {
        let val = std::env::var(&var)
            .map_err(|_| format!("未找到环境变量 '{var}'（由 --pass-env 指定）"))?;
        return Ok(Some(val));
    }
    if from_stdin {
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        let trimmed = buf.trim_end_matches(&['\r', '\n'][..]).to_string();
        return Ok(Some(trimmed));
    }
    Ok(direct)
}

#[derive(Clone)]
struct CliConnMeta {
    config: ConnConfig,
    saved_id: Option<String>,
    name: String,
    readonly: bool,
}

fn resolve_saved_conn(name_or_id: &str, role: &str) -> Result<CliConnMeta, String> {
    let saved = connections::find(name_or_id)
        .ok_or_else(|| format!("未找到名为 '{name_or_id}' 的{role}数据源配置"))?;
    Ok(CliConnMeta {
        config: saved.to_conn_config(None),
        saved_id: Some(saved.id),
        name: saved.name,
        readonly: saved.readonly,
    })
}

fn resolve_cli_conn(
    saved_opt: Option<&str>,
    host: &str,
    port: u16,
    user: &str,
    pass: &str,
    pass_env: Option<&str>,
    use_tls: bool,
    role: &str,
) -> Result<CliConnMeta, Box<dyn std::error::Error>> {
    if let Some(name) = saved_opt {
        return Ok(resolve_saved_conn(name, role)?);
    }
    let effective_pass = match pass_env {
        Some(var) => std::env::var(var)
            .map_err(|_| format!("未找到环境变量 '{var}'（{role}密码）"))?,
        None => pass.to_string(),
    };
    let cfg = conn(host, port, user, &effective_pass, None, use_tls);
    let name = format!("{}:{}", cfg.host, cfg.port);
    Ok(CliConnMeta {
        config: cfg,
        saved_id: None,
        name,
        readonly: false,
    })
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    if let Some(dir) = &cli.data_dir {
        std::env::set_var("ROWBRIDGE_DATA_DIR", dir);
    }

    if let Some(spec_path) = cli.run_detached_task {
        return run_detached_cli_file(spec_path).await;
    }

    let Some(cmd) = cli.cmd else {
        eprintln!("请指定子命令；使用 `rowbridge-cli --help` 查看完整帮助。");
        std::process::exit(2);
    };

    match cmd {
        Cmd::Connections { action } => {
            return handle_connections(action.unwrap_or(ConnAction::List), cli.json).await;
        }
        Cmd::Tasks { action } => {
            return handle_tasks(
                action.unwrap_or(TaskAction::List {
                    limit: 20,
                    status: None,
                }),
                cli.json,
            )
            .await;
        }
        Cmd::Sync {
            config,
            from,
            to,
            tables,
            batch,
            parallel,
            table_parallel,
            cursor,
            write_mode,
            truncate,
            end_id,
            start_id,
            filter,
            latest_rows,
            max_rows_per_sec,
            batch_delay_ms,
            dry_run,
            detach,
            no_adaptive,
            disable_foreign_key_checks,
            relax_sql_mode,
        } => {
            let (src_meta, dst_meta, from_schema, to_schema, tasks, options) =
                if let Some(cfg_path) = config {
                    let job = load_job_config(&cfg_path)?;
                    let src_ref = cli.src_conn.as_deref().or(job.source.as_deref());
                    let dst_ref = cli.dst_conn.as_deref().or(job.target.as_deref());
                    let src_meta = resolve_cli_conn(
                        src_ref,
                        &cli.src_host,
                        cli.src_port,
                        &cli.src_user,
                        &cli.src_pass,
                        cli.src_pass_env.as_deref(),
                        cli.src_tls,
                        "源",
                    )?;
                    let dst_meta = resolve_cli_conn(
                        dst_ref,
                        &cli.dst_host,
                        cli.dst_port,
                        &cli.dst_user,
                        &cli.dst_pass,
                        cli.dst_pass_env.as_deref(),
                        cli.dst_tls,
                        "目标",
                    )?;
                    let src_schema = from.unwrap_or(job.source_schema);
                    let dst_schema = to
                        .or(job.target_schema)
                        .unwrap_or_else(|| src_schema.clone());
                    let mut opts = build_job_options(job.options.unwrap_or_default());
                    apply_cli_option_overrides(
                        &mut opts,
                        batch,
                        parallel,
                        table_parallel,
                        cursor.as_deref(),
                        write_mode.as_deref(),
                        truncate,
                        start_id,
                        end_id,
                        latest_rows,
                        max_rows_per_sec,
                        batch_delay_ms,
                        no_adaptive,
                        disable_foreign_key_checks,
                        relax_sql_mode,
                    )?;
                    let tasks = if !tables.is_empty() {
                        tables
                            .iter()
                            .map(|t| TableTaskConfig {
                                table: t.clone(),
                                src_schema: src_schema.clone(),
                                dst_schema: dst_schema.clone(),
                                filter: filter.clone(),
                                ..Default::default()
                            })
                            .collect()
                    } else {
                        build_job_tables(&src_schema, &dst_schema, job.tables, filter.as_deref())?
                    };
                    (src_meta, dst_meta, src_schema, dst_schema, tasks, opts)
                } else {
                    let from_schema = from.ok_or("未使用 --config 时必须传入 --from <源库名>")?;
                    if tables.is_empty() {
                        return Err("未使用 --config 时必须至少传入一个 --table <表名>".into());
                    }
                    let to_schema = to.unwrap_or_else(|| from_schema.clone());
                    let src_meta = resolve_cli_conn(
                        cli.src_conn.as_deref(),
                        &cli.src_host,
                        cli.src_port,
                        &cli.src_user,
                        &cli.src_pass,
                        cli.src_pass_env.as_deref(),
                        cli.src_tls,
                        "源",
                    )?;
                    let dst_meta = resolve_cli_conn(
                        cli.dst_conn.as_deref(),
                        &cli.dst_host,
                        cli.dst_port,
                        &cli.dst_user,
                        &cli.dst_pass,
                        cli.dst_pass_env.as_deref(),
                        cli.dst_tls,
                        "目标",
                    )?;
                    let tasks: Vec<TableTaskConfig> = tables
                        .iter()
                        .map(|t| TableTaskConfig {
                            table: t.clone(),
                            src_schema: from_schema.clone(),
                            dst_schema: to_schema.clone(),
                            filter: filter.clone(),
                            ..Default::default()
                        })
                        .collect();
                    let mut opts = TaskOptions {
                        parallelism: 1,
                        continue_on_error: true,
                        ..Default::default()
                    };
                    apply_cli_option_overrides(
                        &mut opts,
                        batch,
                        parallel,
                        table_parallel,
                        cursor.as_deref(),
                        write_mode.as_deref(),
                        truncate,
                        start_id,
                        end_id,
                        latest_rows,
                        max_rows_per_sec,
                        batch_delay_ms,
                        no_adaptive,
                        disable_foreign_key_checks,
                        relax_sql_mode,
                    )?;
                    (src_meta, dst_meta, from_schema, to_schema, tasks, opts)
                };

            return execute_sync_command(
                src_meta,
                dst_meta,
                from_schema,
                to_schema,
                tasks,
                options,
                dry_run,
                detach,
                cli.json,
            )
            .await;
        }
        other => {
            let src_meta = resolve_cli_conn(
                cli.src_conn.as_deref(),
                &cli.src_host,
                cli.src_port,
                &cli.src_user,
                &cli.src_pass,
                cli.src_pass_env.as_deref(),
                cli.src_tls,
                "源",
            )?;
            let dst_meta = resolve_cli_conn(
                cli.dst_conn.as_deref(),
                &cli.dst_host,
                cli.dst_port,
                &cli.dst_user,
                &cli.dst_pass,
                cli.dst_pass_env.as_deref(),
                cli.dst_tls,
                "目标",
            )?;
            let src = src_meta.config.clone();
            let dst = dst_meta.config.clone();

            match other {
                Cmd::Schemas => {
                    let mut c = mysql_async::Conn::new(src.to_url()?).await?;
                    let schemas = introspect::list_schemas(&mut c).await?;
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&schemas)?);
                    } else {
                        for s in schemas {
                            println!("{}\t{}", s.name, s.collation.unwrap_or_default());
                        }
                    }
                }
                Cmd::Tables { schema } => {
                    let mut c = mysql_async::Conn::new(src.to_url()?).await?;
                    let tables = introspect::list_tables(&mut c, &schema).await?;
                    let pk_rows = introspect::list_primary_keys(&mut c, &schema).await?;
                    let mut pk_map: std::collections::HashMap<String, Vec<String>> =
                        std::collections::HashMap::new();
                    for (t, col, _seq, _non_unique) in pk_rows {
                        pk_map.entry(t).or_default().push(col);
                    }

                    if cli.json {
                        let out: Vec<_> = tables
                            .iter()
                            .map(|t| {
                                let is_view = t
                                    .table_type
                                    .as_deref()
                                    .map(|ty| ty.eq_ignore_ascii_case("VIEW"))
                                    .unwrap_or(false);
                                let pk = pk_map.get(&t.name).cloned();
                                let syncable =
                                    !is_view && pk.as_ref().map(|p| p.len() == 1).unwrap_or(false);
                                serde_json::json!({
                                    "name": t.name,
                                    "rows_estimate": t.rows_estimate.unwrap_or(0),
                                    "engine": t.engine,
                                    "primary_key": pk.map(|p| p.join(", ")),
                                    "is_view": is_view,
                                    "syncable": syncable,
                                })
                            })
                            .collect();
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    } else {
                        for t in tables {
                            println!(
                                "{}\t{}\t{}",
                                t.name,
                                t.rows_estimate.unwrap_or(0),
                                t.engine.unwrap_or_default()
                            );
                        }
                    }
                }
                Cmd::Describe { schema, table } => {
                    let mut c = mysql_async::Conn::new(src.to_url()?).await?;
                    let d = introspect::table_detail(&mut c, &schema, &table).await?;
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&d)?);
                    } else {
                        println!(
                            "{}.{}  PK={:?}  列={}  触发器={:?}",
                            d.schema,
                            d.table,
                            d.primary_key,
                            d.columns.len(),
                            d.triggers
                        );
                        for col in &d.columns {
                            println!(
                                "  {}  {}  {}  {}",
                                col.name,
                                col.column_type,
                                if col.is_nullable { "NULL" } else { "NOT NULL" },
                                col.extra
                            );
                        }
                        match d.pk_column() {
                            Ok(pk) => println!("可同步主键: {} ({})", pk.name, pk.column_type),
                            Err(e) => println!("不可同步: {e}"),
                        }
                    }
                }
                Cmd::LocatePk {
                    schema,
                    table,
                    filter,
                    index_hint,
                    max_explain_rows,
                    allow_full_scan,
                    dry_run,
                    timeout_ms,
                } => {
                    let mut c = mysql_async::Conn::new(src.to_url()?).await?;
                    let req = LocatePkRangeRequest {
                        schema,
                        table,
                        filter,
                        index_hint,
                        max_explain_rows,
                        allow_full_scan,
                        dry_run,
                        timeout_ms,
                    };
                    let rep = pk_range::locate_pk_range(&mut c, &req).await?;
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&rep)?);
                    } else {
                        println!(
                            "{}.{}  PK={} ({})  估算总行数={}  耗时={}ms",
                            rep.schema,
                            rep.table,
                            rep.pk_column,
                            rep.pk_type,
                            rep.table_rows_estimate,
                            rep.elapsed_ms
                        );
                        println!(
                            "EXPLAIN: type={}  key={}  rows={}  covering={}  extra={}",
                            rep.explain.access_type.as_deref().unwrap_or("NULL"),
                            rep.explain.key.as_deref().unwrap_or("NULL"),
                            rep.explain
                                .rows
                                .map(|r| r.to_string())
                                .unwrap_or_else(|| "NULL".into()),
                            rep.explain.covering_index,
                            rep.explain.extra.as_deref().unwrap_or("-")
                        );
                        if rep.blocked {
                            eprintln!(
                                "[BLOCKED] {}",
                                rep.block_reason
                                    .as_deref()
                                    .unwrap_or("未满足低成本索引查询门槛")
                            );
                        } else if !rep.executed {
                            println!("DRY-RUN 通过：执行计划满足低成本索引门槛，未执行实际查询。");
                        } else if rep.empty {
                            println!("区间结果: 空（当前条件下无匹配记录）");
                        } else {
                            println!(
                                "区间结果: start_id={}  end_id={}  pk_span={}",
                                rep.min_id.as_deref().unwrap_or("-"),
                                rep.max_id.as_deref().unwrap_or("-"),
                                rep.pk_span
                                    .map(|s| s.to_string())
                                    .unwrap_or_else(|| "-".into())
                            );
                        }
                        for w in &rep.warnings {
                            eprintln!("  [WARN] {w}");
                        }
                    }
                    if rep.blocked {
                        std::process::exit(2);
                    }
                }
                Cmd::Schema { from, to, tables } => {
                    if dst_meta.readonly {
                        return Err(format!(
                            "目标数据源 '{}' 已开启只读保护 (readonly=true)，禁止写入",
                            dst_meta.name
                        )
                        .into());
                    }
                    let target_schema = to.unwrap_or_else(|| from.clone());
                    let tasks: Vec<TableTaskConfig> = tables
                        .iter()
                        .map(|t| TableTaskConfig {
                            table: t.clone(),
                            src_schema: from.clone(),
                            dst_schema: target_schema.clone(),
                            ..Default::default()
                        })
                        .collect();
                    let options = TaskOptions::default();
                    let mut sc = mysql_async::Conn::new(src.to_url()?).await?;
                    let mut dc = mysql_async::Conn::new(dst.to_url()?).await?;
                    let same = preflight::same_instance(&src, &dst);
                    let report = preflight::run(&mut sc, &mut dc, &tasks, &options, same).await?;
                    let cfg = TaskConfig {
                        source: src,
                        target: dst,
                        tables: tasks,
                        options,
                    };
                    let res = engine::sync_schema(&cfg, &report).await?;
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&res)?);
                    } else {
                        println!(
                            "表结构同步完成 ({}ms): 建库 {} 个, 建表 {} 个, 补列 {} 处, 错误 {} 个",
                            res.elapsed_ms,
                            res.databases_created.len(),
                            res.tables_created.len(),
                            res.columns_added.len(),
                            res.errors.len(),
                        );
                        for db in &res.databases_created {
                            println!("  [+] 数据库创建: {db}");
                        }
                        for tbl in &res.tables_created {
                            println!("  [+] 表创建: {tbl}");
                        }
                        for col in &res.columns_added {
                            println!("  [+] 列补齐: {col}");
                        }
                        for err in &res.errors {
                            eprintln!("  [-] 失败: {err}");
                        }
                    }
                    if !res.errors.is_empty() {
                        std::process::exit(1);
                    }
                }
                Cmd::Verify {
                    from,
                    to,
                    tables,
                    start_id,
                    end_id,
                    filter,
                    sample_size,
                } => {
                    let target_schema = to.unwrap_or_else(|| from.clone());
                    let specs: Vec<VerifyTableSpec> = tables
                        .iter()
                        .map(|t| VerifyTableSpec {
                            src_schema: from.clone(),
                            table: t.clone(),
                            dst_schema: target_schema.clone(),
                            dst_table: t.clone(),
                            start_id: start_id.clone(),
                            end_id: end_id.clone(),
                            filter: filter.clone(),
                        })
                        .collect();
                    let mut sc = mysql_async::Conn::new(src.to_url()?).await?;
                    let mut dc = mysql_async::Conn::new(dst.to_url()?).await?;
                    let rep = verify::verify_tables(&mut sc, &mut dc, &specs, sample_size).await?;
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&rep)?);
                    } else {
                        for t in &rep.tables {
                            println!(
                                "[{}] {}.{} → {}.{}  源 {:?} / 目标 {:?}  抽样 {} 缺 {} 异 {}",
                                if t.matched { "OK" } else { "DIFF" },
                                t.source_schema,
                                t.table,
                                t.target_schema,
                                t.target_table,
                                t.source_count,
                                t.target_count,
                                t.sampled_rows,
                                t.missing_in_target,
                                t.mismatched_rows,
                            );
                        }
                    }
                    if !rep.all_matched {
                        std::process::exit(1);
                    }
                }
                Cmd::Diff {
                    from,
                    to,
                    tables,
                    ignore_collation,
                    no_ddl,
                    fail_on_diff,
                } => {
                    let target_schema = to.unwrap_or_else(|| from.clone());
                    let specs: Vec<DiffTableSpec> = tables
                        .iter()
                        .map(|t| DiffTableSpec {
                            src_schema: from.clone(),
                            table: t.clone(),
                            dst_schema: target_schema.clone(),
                            dst_table: t.clone(),
                        })
                        .collect();
                    let explicit = if specs.is_empty() {
                        None
                    } else {
                        Some(specs.as_slice())
                    };
                    let opts = DiffOptions {
                        ignore_collation,
                        include_extra_tables: true,
                        include_ddl: !no_ddl,
                    };
                    let mut sc = mysql_async::Conn::new(src.to_url()?).await?;
                    let mut dc = mysql_async::Conn::new(dst.to_url()?).await?;
                    let rep = schema_diff::diff_schema(
                        &mut sc,
                        &mut dc,
                        &from,
                        &target_schema,
                        explicit,
                        &opts,
                    )
                    .await?;
                    if cli.json {
                        println!("{}", serde_json::to_string_pretty(&rep)?);
                    } else {
                        println!(
                            "结构对比 {}.* ({}) → {}.* ({})  [一致 {} / 差异 {} / 目标缺表 {} / 源缺表 {} / 目标多表 {}] ({}ms)",
                            rep.source_schema,
                            rep.source_version,
                            rep.target_schema,
                            rep.target_version,
                            rep.identical_count,
                            rep.different_count,
                            rep.missing_in_target_count,
                            rep.missing_in_source_count,
                            rep.extra_target_tables.len(),
                            rep.elapsed_ms,
                        );
                        for t in &rep.tables {
                            let tag = match t.status.as_str() {
                                "identical" => "OK  ",
                                "missing_in_target" => "MISS",
                                "missing_in_source" => "SRC?",
                                _ => "DIFF",
                            };
                            println!(
                                "  [{tag}] {}.{} → {}.{}  (缺列 {} / 多列 {} / 改列 {} / 索引差异 {})",
                                t.source_schema,
                                t.table,
                                t.target_schema,
                                t.target_table,
                                t.missing_columns.len(),
                                t.extra_columns.len(),
                                t.changed_columns.len(),
                                t.missing_indexes.len()
                                    + t.extra_indexes.len()
                                    + t.changed_indexes.len(),
                            );
                            for c in &t.missing_columns {
                                if t.status == "different" {
                                    println!("      + 缺列: {} ({})", c.name, c.column_type);
                                }
                            }
                            for c in &t.extra_columns {
                                println!("      - 多列: {} ({})", c.name, c.column_type);
                            }
                            for c in &t.changed_columns {
                                let risk = c
                                    .risk
                                    .as_deref()
                                    .map(|r| format!(" [风险:{r}]"))
                                    .unwrap_or_default();
                                println!(
                                    "      ~ 改列: {} [{}]{risk}  源: {} (null={})  目标: {} (null={})",
                                    c.column,
                                    c.changed_fields.join(","),
                                    c.source.column_type,
                                    c.source.is_nullable,
                                    c.target.column_type,
                                    c.target.is_nullable,
                                );
                            }
                            for idx in &t.missing_indexes {
                                if t.status == "different" {
                                    println!(
                                        "      + 缺索引: {} ({}{})",
                                        idx.name,
                                        if idx.unique { "UNIQUE " } else { "" },
                                        idx.columns.join(", ")
                                    );
                                }
                            }
                            for idx in &t.extra_indexes {
                                println!(
                                    "      - 多索引: {} ({}{})",
                                    idx.name,
                                    if idx.unique { "UNIQUE " } else { "" },
                                    idx.columns.join(", ")
                                );
                            }
                            for idx in &t.changed_indexes {
                                println!(
                                    "      ~ 改索引: {}  源: ({}{})  目标: ({}{})",
                                    idx.name,
                                    if idx.source.unique { "UNIQUE " } else { "" },
                                    idx.source.columns.join(", "),
                                    if idx.target.unique { "UNIQUE " } else { "" },
                                    idx.target.columns.join(", "),
                                );
                            }
                        }
                        if !rep.extra_target_tables.is_empty() {
                            println!(
                                "  目标库多出的表: {}",
                                rep.extra_target_tables.join(", ")
                            );
                        }
                    }
                    if fail_on_diff && !rep.all_identical {
                        std::process::exit(1);
                    }
                }
                Cmd::Connections { .. } | Cmd::Tasks { .. } | Cmd::Sync { .. } => unreachable!(),
            }
        }
    }

    Ok(())
}

// ============================================================================
// 数据源管理子命令
// ============================================================================

async fn handle_connections(
    action: ConnAction,
    is_json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        ConnAction::List => {
            let conns = connections::list().unwrap_or_default();
            if is_json {
                let summaries: Vec<_> = conns.iter().map(|c| c.safe_summary()).collect();
                println!("{}", serde_json::to_string_pretty(&summaries)?);
            } else if conns.is_empty() {
                println!(
                    "（暂无已保存数据源，配置目录: {}）",
                    connections::config_dir()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default()
                );
            } else {
                for c in conns {
                    let ro = if c.readonly { " [只读]" } else { "" };
                    let tls = if c.use_tls { " [TLS]" } else { "" };
                    println!(
                        "{}\t{}{}{}\t{}@{}:{}",
                        c.id, c.name, ro, tls, c.username, c.host, c.port
                    );
                }
            }
        }
        ConnAction::Add {
            id,
            name,
            host,
            port,
            user,
            pass,
            pass_env,
            pass_stdin,
            tls,
            readonly,
            last_schema,
        } => {
            connections::init()?;
            let name = name.trim().to_string();
            let host = host.trim().to_string();
            let user = user.trim().to_string();
            if name.is_empty() || host.is_empty() || user.is_empty() {
                return Err("--name、--host、--user 均不能为空".into());
            }
            let password = resolve_secret(pass, pass_env, pass_stdin)?.unwrap_or_default();
            let conn_id = id
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("conn_{}", now_ms()));

            let existing = connections::list().unwrap_or_default();
            if existing
                .iter()
                .any(|c| c.id != conn_id && c.name.eq_ignore_ascii_case(&name))
            {
                return Err(format!(
                    "已存在同名数据源 '{name}'，请更换名称或使用 `connections edit` 修改"
                )
                .into());
            }

            let saved = SavedConnection {
                id: conn_id.clone(),
                name,
                host,
                port,
                username: user,
                password,
                use_tls: tls,
                last_schema,
                readonly,
            };
            let summary = saved.safe_summary();
            connections::upsert(saved)?;
            if is_json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                println!("已保存数据源: {} ({conn_id})", summary["name"]);
            }
        }
        ConnAction::Edit {
            target,
            name,
            host,
            port,
            user,
            pass,
            pass_env,
            pass_stdin,
            tls,
            readonly,
            last_schema,
        } => {
            let mut saved = connections::find(&target)
                .ok_or_else(|| format!("未找到数据源 '{target}'"))?;
            if let Some(n) = name {
                let n = n.trim().to_string();
                if n.is_empty() {
                    return Err("--name 不能为空".into());
                }
                saved.name = n;
            }
            if let Some(h) = host {
                saved.host = h.trim().to_string();
            }
            if let Some(p) = port {
                saved.port = p;
            }
            if let Some(u) = user {
                saved.username = u.trim().to_string();
            }
            if let Some(pw) = resolve_secret(pass, pass_env, pass_stdin)? {
                saved.password = pw;
            }
            if let Some(t) = tls {
                saved.use_tls = t;
            }
            if let Some(ro) = readonly {
                saved.readonly = ro;
            }
            if let Some(s) = last_schema {
                saved.last_schema = Some(s);
            }
            let summary = saved.safe_summary();
            connections::upsert(saved)?;
            if is_json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                println!("已更新数据源: {} ({})", summary["name"], summary["id"]);
            }
        }
        ConnAction::SetReadonly { target, readonly } => {
            let mut saved = connections::find(&target)
                .ok_or_else(|| format!("未找到数据源 '{target}'"))?;
            saved.readonly = readonly;
            let summary = saved.safe_summary();
            connections::upsert(saved)?;
            if is_json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                println!(
                    "数据源 '{}' 已{}",
                    summary["name"].as_str().unwrap_or(&target),
                    if readonly { "开启只读保护" } else { "解除只读保护" }
                );
            }
        }
        ConnAction::Remove { target } => {
            let saved = connections::find(&target)
                .ok_or_else(|| format!("未找到数据源 '{target}'"))?;
            connections::remove(&saved.id)?;
            if is_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "removed": true,
                        "id": saved.id,
                        "name": saved.name
                    }))?
                );
            } else {
                println!("已删除数据源: {} ({})", saved.name, saved.id);
            }
        }
        ConnAction::Test { target } => {
            let saved = connections::find(&target)
                .ok_or_else(|| format!("未找到数据源 '{target}'"))?;
            let cfg = saved.to_conn_config(None);
            let mut c = mysql_async::Conn::new(cfg.to_url()?).await?;
            let ver = introspect::server_version(&mut c).await?;
            let is_mariadb = introspect::is_mariadb(&mut c).await.unwrap_or(false);
            let schemas = introspect::list_schemas(&mut c).await?.len();
            let max_packet = introspect::max_allowed_packet(&mut c).await.unwrap_or(0);
            let _ = c.disconnect().await;

            let ver_str = format!("{}.{}.{}", ver.0, ver.1, ver.2);
            if is_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": true,
                        "id": saved.id,
                        "name": saved.name,
                        "readonly": saved.readonly,
                        "server_version": ver_str,
                        "is_mariadb": is_mariadb,
                        "schema_count": schemas,
                        "max_allowed_packet": max_packet
                    }))?
                );
            } else {
                println!(
                    "✓ {} ({}:{}) 连接成功 · {} {} · {} 个库 · max_allowed_packet={}MB{}",
                    saved.name,
                    saved.host,
                    saved.port,
                    if is_mariadb { "MariaDB" } else { "MySQL" },
                    ver_str,
                    schemas,
                    max_packet / (1024 * 1024),
                    if saved.readonly { " · [只读保护]" } else { "" }
                );
            }
        }
    }
    Ok(())
}

// ============================================================================
// 任务查询与跨进程控制子命令
// ============================================================================

async fn handle_tasks(
    action: TaskAction,
    is_json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    store::init()?;
    let _ = store::reconcile_stale_tasks(now_ms(), STALE_HEARTBEAT_TIMEOUT_MS);

    match action {
        TaskAction::List { limit, status } => {
            let mut rows = store::recent_tasks(limit.clamp(1, 200))?;
            if let Some(st) = status.as_deref() {
                rows.retain(|r| r.status.eq_ignore_ascii_case(st));
            }
            if is_json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else if rows.is_empty() {
                println!("（暂无匹配任务记录）");
            } else {
                for r in rows {
                    let src = if r.src_name.is_empty() { &r.src } else { &r.src_name };
                    let dst = if r.dst_name.is_empty() { &r.dst } else { &r.dst_name };
                    println!(
                        "{}\t[{}]\t[{}]\t{} → {}\t{} 行\t成功{}/失败{}\t{}ms",
                        r.id,
                        r.trigger_source,
                        r.status,
                        src,
                        dst,
                        r.total_rows,
                        r.succeeded,
                        r.failed,
                        r.elapsed_ms
                    );
                }
            }
        }
        TaskAction::Show { task_id, logs } => {
            let summary = store::get_task_summary(&task_id)?
                .ok_or_else(|| format!("未找到任务 '{task_id}'"))?;
            let tables = summary.parsed_progress();
            let log_rows = store::task_logs(&task_id, logs.clamp(1, 500)).unwrap_or_default();
            if is_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "task": summary,
                        "tables": tables,
                        "logs": log_rows,
                    }))?
                );
            } else {
                println!(
                    "任务: {}  来源: {}  状态: {}  PID: {:?}",
                    summary.id, summary.trigger_source, summary.status, summary.pid
                );
                println!(
                    "通道: {} ({}) → {} ({})",
                    if summary.src_name.is_empty() { &summary.src } else { &summary.src_name },
                    summary.src,
                    if summary.dst_name.is_empty() { &summary.dst } else { &summary.dst_name },
                    summary.dst
                );
                println!(
                    "汇总: {} 行 · 成功 {} / 失败 {} · 耗时 {}ms",
                    summary.total_rows, summary.succeeded, summary.failed, summary.elapsed_ms
                );
                if let Some(err) = &summary.error {
                    println!("错误/说明: {err}");
                }
                if !tables.is_empty() {
                    println!("\n各表进度:");
                    for t in &tables {
                        println!(
                            "  - {} [{}]  {}/{} 行  游标={}  {:.0} 行/s{}",
                            t.table,
                            t.status,
                            t.rows,
                            t.planned,
                            if t.cursor.is_empty() { "-" } else { &t.cursor },
                            t.rps,
                            t.error
                                .as_deref()
                                .map(|e| format!("  ERR: {e}"))
                                .unwrap_or_default()
                        );
                        for sp in &t.shards {
                            println!(
                                "      #{} {} [{}] {:.1}% · {} 行 · {:.0} 行/s",
                                sp.index + 1,
                                sp.range,
                                sp.status,
                                sp.percent,
                                sp.rows,
                                sp.rps
                            );
                        }
                    }
                }
                if !log_rows.is_empty() {
                    println!("\n近期日志 ({} 条):", log_rows.len());
                    for l in &log_rows {
                        println!(
                            "  [{}] {:?} {}",
                            l.level, l.table_name, l.message
                        );
                    }
                }
            }
        }
        TaskAction::Pause { task_id } => {
            store::send_control_cmd(&task_id, "pause")?;
            if is_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &serde_json::json!({ "ok": true, "task_id": task_id, "action": "pause" })
                    )?
                );
            } else {
                println!("已向任务 {task_id} 下发暂停指令");
            }
        }
        TaskAction::Resume { task_id } => {
            store::send_control_cmd(&task_id, "resume")?;
            if is_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &serde_json::json!({ "ok": true, "task_id": task_id, "action": "resume" })
                    )?
                );
            } else {
                println!("已向任务 {task_id} 下发继续运行指令");
            }
        }
        TaskAction::Cancel { task_id } => {
            store::send_control_cmd(&task_id, "cancel")?;
            if is_json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &serde_json::json!({ "ok": true, "task_id": task_id, "action": "cancel" })
                    )?
                );
            } else {
                println!("已向任务 {task_id} 下发取消指令");
            }
        }
        TaskAction::ResumeRun { task_id, detach } => {
            let summary = store::get_task_summary(&task_id)?
                .ok_or_else(|| format!("未找到任务 '{task_id}'"))?;
            let resume_cfg = summary
                .parsed_resume_config()
                .ok_or_else(|| format!("任务 '{task_id}' 未保存脱敏续跑配置，无法一键续跑"))?;
            let src_id = resume_cfg
                .src_conn_id
                .as_deref()
                .ok_or("该任务未关联已保存的源数据源 ID，无法续跑")?;
            let dst_id = resume_cfg
                .dst_conn_id
                .as_deref()
                .ok_or("该任务未关联已保存的目标数据源 ID，无法续跑")?;

            let src_meta = resolve_saved_conn(src_id, "源")?;
            let dst_meta = resolve_saved_conn(dst_id, "目标")?;

            let mut options = resume_cfg.options;
            options.cursor_start = CursorStart::Resume;
            options.truncate_target = false;
            options.latest_rows = None;

            let mut tables = resume_cfg.tables;
            for t in &mut tables {
                t.cursor_start = Some(CursorStart::Resume);
                t.truncate_target = Some(false);
                t.latest_rows = None;
            }

            return execute_sync_command(
                src_meta,
                dst_meta,
                resume_cfg.source_schema,
                resume_cfg.target_schema,
                tables,
                options,
                false,
                detach,
                is_json,
            )
            .await;
        }
    }
    Ok(())
}

// ============================================================================
// 声明式任务文件解析
// ============================================================================

fn load_job_config(path: &Path) -> Result<CliJobConfig, Box<dyn std::error::Error>> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("读取任务配置文件 '{}' 失败: {e}", path.display()))?;
    let cfg: CliJobConfig = serde_json::from_str(&text)
        .map_err(|e| format!("解析任务配置文件 '{}' 失败: {e}", path.display()))?;
    if cfg.source_schema.trim().is_empty() {
        return Err("任务配置文件缺少 source_schema".into());
    }
    if cfg.tables.is_empty() {
        return Err("任务配置文件 tables 不能为空".into());
    }
    Ok(cfg)
}

fn build_job_options(input: JobOptionsInput) -> TaskOptions {
    let mut opts = TaskOptions {
        continue_on_error: true,
        ..Default::default()
    };
    if let Some(v) = input.parallelism {
        opts.parallelism = v.max(1);
    }
    if let Some(v) = input.table_parallelism {
        opts.table_parallelism = v.max(1);
    }
    if let Some(v) = input.batch_size {
        opts.batch_size = v.max(1);
    }
    if let Some(v) = input.max_batch_size {
        opts.max_batch_size = v.max(opts.batch_size);
    }
    if let Some(v) = input.adaptive_batch {
        opts.adaptive_batch = v;
    }
    if let Some(v) = input.cursor_start {
        opts.cursor_start = v;
    }
    if let Some(v) = input.write_mode {
        opts.write_mode = v;
    }
    if let Some(v) = input.start_id {
        if !v.trim().is_empty() {
            opts.start_id = Some(v);
            if input.cursor_start.is_none() {
                opts.cursor_start = CursorStart::Custom;
            }
        }
    }
    if let Some(v) = input.end_id {
        if !v.trim().is_empty() {
            opts.end_id = Some(v);
        }
    }
    if let Some(v) = input.create_table {
        opts.create_table = v;
    }
    if let Some(v) = input.create_database {
        opts.create_database = v;
    }
    if let Some(v) = input.strip_foreign_keys {
        opts.strip_foreign_keys = v;
    }
    if let Some(v) = input.strip_auto_increment {
        opts.strip_auto_increment = v;
    }
    if let Some(v) = input.map_collation {
        opts.map_collation = v;
    }
    if let Some(v) = input.compat_57_ddl {
        opts.compat_57_ddl = v;
    }
    if let Some(v) = input.add_missing_columns {
        opts.add_missing_columns = v;
    }
    if let Some(v) = input.disable_foreign_key_checks {
        opts.disable_foreign_key_checks = v;
    }
    if let Some(v) = input.truncate_target {
        opts.truncate_target = v;
    }
    if let Some(v) = input.relax_sql_mode {
        opts.relax_sql_mode = v;
    }
    if let Some(v) = input.continue_on_error {
        opts.continue_on_error = v;
    }
    if let Some(v) = input.max_retries {
        opts.max_retries = v;
    }
    if let Some(v) = input.latest_rows {
        opts.latest_rows = (v > 0).then_some(v);
    }
    if let Some(v) = input.max_rows_per_sec {
        opts.max_rows_per_sec = (v > 0).then_some(v);
    }
    if let Some(v) = input.batch_delay_ms {
        opts.batch_delay_ms = v;
    }
    opts
}

#[allow(clippy::too_many_arguments)]
fn apply_cli_option_overrides(
    opts: &mut TaskOptions,
    batch: Option<usize>,
    parallel: Option<usize>,
    table_parallel: Option<usize>,
    cursor: Option<&str>,
    write_mode: Option<&str>,
    truncate: bool,
    start_id: Option<String>,
    end_id: Option<String>,
    latest_rows: Option<u64>,
    max_rows_per_sec: Option<u64>,
    batch_delay_ms: Option<u64>,
    no_adaptive: bool,
    disable_foreign_key_checks: bool,
    relax_sql_mode: bool,
) -> Result<(), String> {
    if let Some(v) = batch {
        opts.batch_size = v.max(1);
    }
    if let Some(v) = parallel {
        opts.parallelism = v.max(1);
    }
    if let Some(v) = table_parallel {
        opts.table_parallelism = v.max(1);
    }
    if let Some(c) = cursor {
        opts.cursor_start = match c.to_ascii_lowercase().as_str() {
            "full" => CursorStart::Full,
            "resume" => CursorStart::Resume,
            "custom" => CursorStart::Custom,
            other => return Err(format!("无效的 --cursor 值: '{other}'（可选 full | resume | custom）")),
        };
    }
    if let Some(wm) = write_mode {
        opts.write_mode = match wm.to_ascii_lowercase().as_str() {
            "upsert" => WriteMode::Upsert,
            "insert-ignore" | "insert_ignore" => WriteMode::InsertIgnore,
            other => {
                return Err(format!(
                    "无效的 --write-mode 值: '{other}'（可选 upsert | insert-ignore）"
                ))
            }
        };
    }
    if truncate {
        opts.truncate_target = true;
    }
    if let Some(s) = start_id {
        opts.start_id = Some(s);
        opts.cursor_start = CursorStart::Custom;
    }
    if let Some(e) = end_id {
        opts.end_id = Some(e);
    }
    if let Some(n) = latest_rows {
        opts.latest_rows = (n > 0).then_some(n);
    }
    if let Some(r) = max_rows_per_sec {
        opts.max_rows_per_sec = (r > 0).then_some(r);
    }
    if let Some(d) = batch_delay_ms {
        opts.batch_delay_ms = d;
    }
    if no_adaptive {
        opts.adaptive_batch = false;
    }
    if disable_foreign_key_checks {
        opts.disable_foreign_key_checks = true;
    }
    if relax_sql_mode {
        opts.relax_sql_mode = true;
    }
    Ok(())
}

fn build_job_tables(
    src_schema: &str,
    dst_schema: &str,
    items: Vec<JobTableInput>,
    global_filter_override: Option<&str>,
) -> Result<Vec<TableTaskConfig>, String> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item {
            JobTableInput::Name(t) => {
                let t = t.trim().to_string();
                if t.is_empty() {
                    return Err("任务配置中表名不能为空".into());
                }
                out.push(TableTaskConfig {
                    table: t,
                    src_schema: src_schema.to_string(),
                    dst_schema: dst_schema.to_string(),
                    filter: global_filter_override.map(String::from),
                    ..Default::default()
                });
            }
            JobTableInput::Spec(s) => {
                let t = s.table.trim().to_string();
                if t.is_empty() {
                    return Err("任务配置中 table 不能为空".into());
                }
                let cursor_start = match (s.cursor_start, &s.start_id) {
                    (Some(c), _) => Some(c),
                    (None, Some(_)) => Some(CursorStart::Custom),
                    (None, None) => None,
                };
                out.push(TableTaskConfig {
                    table: t,
                    src_schema: src_schema.to_string(),
                    dst_schema: dst_schema.to_string(),
                    dst_table: s.dst_table,
                    columns: s.columns,
                    cursor_start,
                    start_id: s.start_id,
                    end_id: s.end_id,
                    truncate_target: s.truncate_target,
                    create_table: s.create_table,
                    strip_foreign_keys: s.strip_foreign_keys,
                    strip_auto_increment: s.strip_auto_increment,
                    map_collation: s.map_collation,
                    compat_57_ddl: s.compat_57_ddl,
                    continue_on_error: s.continue_on_error,
                    filter: global_filter_override.map(String::from).or(s.filter),
                    table_parallelism: s.table_parallelism,
                    latest_rows: s.latest_rows.filter(|&n| n > 0),
                });
            }
        }
    }
    Ok(out)
}

// ============================================================================
// 同步执行与脱离会话后台进程（--detach）
// ============================================================================

#[allow(clippy::too_many_arguments)]
async fn execute_sync_command(
    src_meta: CliConnMeta,
    dst_meta: CliConnMeta,
    from_schema: String,
    to_schema: String,
    tasks: Vec<TableTaskConfig>,
    options: TaskOptions,
    dry_run: bool,
    detach: bool,
    is_json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    if !dry_run && dst_meta.readonly {
        return Err(format!(
            "目标数据源 '{}' 已开启只读保护 (readonly=true)，禁止写入",
            dst_meta.name
        )
        .into());
    }

    let src = src_meta.config.clone();
    let dst = dst_meta.config.clone();
    let mut sc = mysql_async::Conn::new(src.to_url()?).await?;
    let mut dc = mysql_async::Conn::new(dst.to_url()?).await?;
    let same = preflight::same_instance(&src, &dst);
    let report = preflight::run(&mut sc, &mut dc, &tasks, &options, same).await?;
    let _ = sc.disconnect().await;
    let _ = dc.disconnect().await;

    if dry_run {
        if is_json {
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            println!(
                "源版本 {} / 目标版本 {}",
                report.source_version, report.target_version
            );
            for t in &report.tables {
                println!(
                    "\n[{}{}] {}.{} → {}.{}  {} 行(估算)  max_pk={:?} → {:?}",
                    if t.syncable { "OK " } else { "SKIP " },
                    if t.needs_create_table {
                        "需建表"
                    } else {
                        "表已存在"
                    },
                    t.source_schema,
                    t.table,
                    t.target_schema,
                    t.target_table,
                    t.planned_rows,
                    t.source_max_pk,
                    t.target_max_pk
                );
                println!(
                    "    预计同步 {} 行（{}）{}",
                    t.planned_rows,
                    if t.planned_rows_exact {
                        "源库精确统计"
                    } else {
                        "区间估算"
                    },
                    if t.table_parallelism > 1 {
                        format!(" · 单表并行 {} 线程", t.table_parallelism)
                    } else {
                        String::new()
                    }
                );
                for c in &t.checks {
                    println!("    [{:?}] {}", c.severity, c.message);
                }
            }
            println!("\n(仅预检)");
        }
        return Ok(());
    }

    if report.any_blocking_error() {
        if is_json {
            eprintln!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            println!("\n存在阻塞项，终止。");
            for t in &report.tables {
                for c in &t.checks {
                    if c.severity == preflight::Severity::Error {
                        println!("  [ERROR] {}: {}", t.table, c.message);
                    }
                }
            }
        }
        std::process::exit(1);
    }

    let started_at_ms = now_ms();
    let task_id = format!("cli_task_{}_{}", started_at_ms / 1000, std::process::id());
    let cfg = TaskConfig {
        source: src,
        target: dst,
        tables: tasks,
        options,
    };

    if detach {
        let spec = DetachedCliSpec {
            task_id: task_id.clone(),
            started_at_ms,
            src_saved_id: src_meta.saved_id.clone(),
            dst_saved_id: dst_meta.saved_id.clone(),
            src_name: src_meta.name.clone(),
            dst_name: dst_meta.name.clone(),
            from_schema: from_schema.clone(),
            to_schema: to_schema.clone(),
            cfg,
            report,
        };
        let child_pid = spawn_detached_cli_sync(&spec)?;
        if is_json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "task_id": task_id,
                    "status": "running",
                    "detached": true,
                    "pid": child_pid,
                    "source": src_meta.name,
                    "target": dst_meta.name,
                    "source_schema": from_schema,
                    "target_schema": to_schema
                }))?
            );
        } else {
            println!("已在独立后台进程启动同步任务（关闭 SSH 不中断）");
            println!("  task_id: {task_id}");
            println!("  pid:     {child_pid}");
            println!("  查进度:  rowbridge-cli tasks show {task_id}");
            println!("  控任务:  rowbridge-cli tasks pause|resume|cancel {task_id}");
        }
        return Ok(());
    }

    run_sync_in_process(
        task_id,
        started_at_ms,
        src_meta.saved_id,
        dst_meta.saved_id,
        src_meta.name,
        dst_meta.name,
        from_schema,
        to_schema,
        cfg,
        report,
        is_json,
        false,
    )
    .await
}

fn spawn_detached_cli_sync(spec: &DetachedCliSpec) -> Result<u32, Box<dyn std::error::Error>> {
    let _ = store::init();
    let base_dir = connections::config_dir()?;
    let tmp_dir = base_dir.join("tmp");
    std::fs::create_dir_all(&tmp_dir)?;

    // 预先落库，保证父进程返回后 `tasks show <task_id>` 立刻可查到
    let initial_prog = initial_progress_from_report(&spec.report);
    let init_prog_json = serde_json::to_string(&initial_prog).ok();
    let resume_cfg = ResumeTaskConfig {
        src_conn_id: spec.src_saved_id.clone(),
        dst_conn_id: spec.dst_saved_id.clone(),
        source_schema: spec.from_schema.clone(),
        target_schema: spec.to_schema.clone(),
        tables: spec.cfg.tables.clone(),
        options: spec.cfg.options.clone(),
    };
    let resume_json = serde_json::to_string(&resume_cfg).ok();
    let store_src = format!("{}:{}/{}", spec.cfg.source.host, spec.cfg.source.port, spec.from_schema);
    let store_dst = format!("{}:{}/{}", spec.cfg.target.host, spec.cfg.target.port, spec.to_schema);

    let spec_path = tmp_dir.join(format!("cli-detach-{}.json", spec.task_id));
    let payload = serde_json::to_vec(spec)?;
    std::fs::write(&spec_path, payload)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&spec_path, std::fs::Permissions::from_mode(0o600));
    }

    let exe = std::env::current_exe()?;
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
        format!("拉起独立后台同步进程失败: {e}")
    })?;
    let child_pid = child.id();

    let _ = store::record_task_start_meta(&TaskStartMeta {
        id: &spec.task_id,
        src: &store_src,
        dst: &store_dst,
        src_name: &spec.src_name,
        dst_name: &spec.dst_name,
        status: "running",
        started_at: spec.started_at_ms,
        trigger_source: "cli",
        pid: Some(child_pid),
        progress_json: init_prog_json.as_deref(),
        resume_config_json: resume_json.as_deref(),
    });

    Ok(child_pid)
}

async fn run_detached_cli_file(spec_path: PathBuf) -> Result<(), Box<dyn std::error::Error>> {
    let raw = std::fs::read_to_string(&spec_path)?;
    // 立即删除含凭据的临时文件
    let _ = std::fs::remove_file(&spec_path);
    let spec: DetachedCliSpec = serde_json::from_str(&raw)?;
    run_sync_in_process(
        spec.task_id,
        spec.started_at_ms,
        spec.src_saved_id,
        spec.dst_saved_id,
        spec.src_name,
        spec.dst_name,
        spec.from_schema,
        spec.to_schema,
        spec.cfg,
        spec.report,
        false,
        true,
    )
    .await
}

fn initial_progress_from_report(report: &PreflightReport) -> Vec<StoreTableProgress> {
    report
        .tables
        .iter()
        .map(|t| StoreTableProgress {
            table: t.table.clone(),
            target_table: t.target_table.clone(),
            planned: t.planned_rows,
            rows: 0,
            cursor: String::new(),
            rps: 0.0,
            status: "pending".into(),
            error: None,
            shards: Vec::new(),
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn run_sync_in_process(
    task_id: String,
    started_at_ms: i64,
    src_saved_id: Option<String>,
    dst_saved_id: Option<String>,
    src_name: String,
    dst_name: String,
    from_schema: String,
    to_schema: String,
    cfg: TaskConfig,
    report: PreflightReport,
    is_json: bool,
    quiet: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let _ = store::init();
    let started_instant = Instant::now();
    let store_src = format!("{}:{}/{}", cfg.source.host, cfg.source.port, from_schema);
    let store_dst = format!("{}:{}/{}", cfg.target.host, cfg.target.port, to_schema);

    let initial_prog = initial_progress_from_report(&report);
    let init_prog_json = serde_json::to_string(&initial_prog).ok();
    let resume_cfg = ResumeTaskConfig {
        src_conn_id: src_saved_id,
        dst_conn_id: dst_saved_id,
        source_schema: from_schema,
        target_schema: to_schema,
        tables: cfg.tables.clone(),
        options: cfg.options.clone(),
    };
    let resume_json = serde_json::to_string(&resume_cfg).ok();
    let _ = store::record_task_start_meta(&TaskStartMeta {
        id: &task_id,
        src: &store_src,
        dst: &store_dst,
        src_name: &src_name,
        dst_name: &dst_name,
        status: "running",
        started_at: started_at_ms,
        trigger_source: "cli",
        pid: Some(std::process::id()),
        progress_json: init_prog_json.as_deref(),
        resume_config_json: resume_json.as_deref(),
    });

    let prog_state = Arc::new(RwLock::new(initial_prog));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let sink = EventSink::new(tx);
    let cancel = CancellationToken::new();
    let pause = PauseController::new();
    let ctrl_stop = CancellationToken::new();

    // 跨进程控制监听 + 周期心跳
    {
        let tid = task_id.clone();
        let cancel_c = cancel.clone();
        let pause_c = pause.clone();
        let stop_c = ctrl_stop.clone();
        let prog_c = Arc::clone(&prog_state);
        tokio::spawn(async move {
            let mut hb_tick: u32 = 0;
            loop {
                tokio::select! {
                    _ = stop_c.cancelled() => break,
                    _ = tokio::time::sleep(Duration::from_millis(300)) => {}
                }
                hb_tick = hb_tick.wrapping_add(1);
                if let Ok(Some(cmd)) = store::take_control_cmd(&tid) {
                    match cmd.as_str() {
                        "pause" => {
                            pause_c.pause();
                            let _ = store::append_log(
                                &tid,
                                now_ms(),
                                "warn",
                                None,
                                "收到跨进程暂停指令，任务已暂停",
                            );
                        }
                        "resume" => {
                            pause_c.resume();
                            let _ = store::append_log(
                                &tid,
                                now_ms(),
                                "info",
                                None,
                                "收到跨进程恢复指令，任务继续运行",
                            );
                        }
                        "cancel" => {
                            cancel_c.cancel();
                            pause_c.resume();
                            let _ = store::append_log(
                                &tid,
                                now_ms(),
                                "warn",
                                None,
                                "收到跨进程取消指令，正在优雅停止",
                            );
                        }
                        _ => {}
                    }
                }
                if hb_tick % 10 == 0 {
                    let (total_rows, done_c, fail_c, pjson) = {
                        let guard = prog_c.read().unwrap();
                        let total: u64 = guard.iter().map(|t| t.rows).sum();
                        let done = guard.iter().filter(|t| t.status == "done").count();
                        let fail = guard.iter().filter(|t| t.status == "failed").count();
                        (total, done, fail, serde_json::to_string(&*guard).ok())
                    };
                    let status = if pause_c.is_paused() {
                        "paused"
                    } else {
                        "running"
                    };
                    let _ = store::record_task_progress_snapshot(
                        &tid,
                        status,
                        total_rows,
                        done_c,
                        fail_c,
                        started_instant.elapsed().as_millis() as u64,
                        pjson.as_deref(),
                        now_ms(),
                    );
                }
            }
        });
    }

    let tid_for_events = task_id.clone();
    let prog_for_events = Arc::clone(&prog_state);
    let pause_for_events = pause.clone();
    let printer = tokio::spawn(async move {
        let mut last_flush = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now);
        while let Some(e) = rx.recv().await {
            let is_batch = matches!(e, Event::BatchDone { .. } | Event::ShardBatchDone { .. });
            {
                let mut guard = prog_for_events.write().unwrap();
                fn find_t<'a>(
                    list: &'a mut [StoreTableProgress],
                    name: &str,
                ) -> Option<&'a mut StoreTableProgress> {
                    list.iter_mut()
                        .find(|t| t.table == name || t.target_table == name)
                }
                match &e {
                    Event::TableStarted { table, .. } => {
                        if let Some(t) = find_t(&mut guard, table) {
                            t.status = "running".into();
                        }
                    }
                    Event::TableShardsPlanned { table, shards } => {
                        if let Some(t) = find_t(&mut guard, table) {
                            t.shards = shards
                                .iter()
                                .map(|s| StoreShardProgress {
                                    index: s.index,
                                    total: s.total,
                                    range: s.range.clone(),
                                    rows: 0,
                                    cursor: String::new(),
                                    rps: 0.0,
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
                        if let Some(t) = find_t(&mut guard, table) {
                            if let Some(sp) = t.shards.iter_mut().find(|s| s.index == *shard_index)
                            {
                                sp.rows = *total_rows;
                                sp.cursor = cursor.clone();
                                sp.rps = *rows_per_sec;
                                sp.percent = *percent;
                                sp.status = "running".into();
                            }
                        }
                    }
                    Event::ShardDone {
                        table,
                        shard_index,
                        rows,
                        ..
                    } => {
                        if let Some(t) = find_t(&mut guard, table) {
                            if let Some(sp) = t.shards.iter_mut().find(|s| s.index == *shard_index)
                            {
                                sp.rows = *rows;
                                sp.percent = 100.0;
                                sp.status = "done".into();
                            }
                        }
                    }
                    Event::BatchDone {
                        table,
                        total_rows,
                        cursor,
                        rows_per_sec,
                        ..
                    } => {
                        if let Some(t) = find_t(&mut guard, table) {
                            t.rows = *total_rows;
                            t.cursor = cursor.clone();
                            t.rps = *rows_per_sec;
                            t.status = "running".into();
                        }
                    }
                    Event::TableDone { table, rows, .. } => {
                        if let Some(t) = find_t(&mut guard, table) {
                            t.rows = *rows;
                            t.status = "done".into();
                        }
                        let _ = store::append_log(
                            &tid_for_events,
                            now_ms(),
                            "info",
                            Some(table.as_str()),
                            &format!("完成 {rows} 行"),
                        );
                    }
                    Event::TableFailed { table, error } => {
                        if let Some(t) = find_t(&mut guard, table) {
                            t.status = "failed".into();
                            t.error = Some(error.clone());
                        }
                        let _ = store::append_log(
                            &tid_for_events,
                            now_ms(),
                            "error",
                            Some(table.as_str()),
                            &format!("失败: {error}"),
                        );
                    }
                    Event::Warning { table, message } => {
                        let _ = store::append_log(
                            &tid_for_events,
                            now_ms(),
                            "warn",
                            table.as_deref(),
                            message,
                        );
                    }
                    Event::Log {
                        table,
                        level,
                        message,
                    } => {
                        let _ = store::append_log(
                            &tid_for_events,
                            now_ms(),
                            level,
                            table.as_deref(),
                            message,
                        );
                    }
                    _ => {}
                }
                if !is_batch || last_flush.elapsed() >= Duration::from_millis(500) {
                    last_flush = Instant::now();
                    let status = if pause_for_events.is_paused() {
                        "paused"
                    } else {
                        "running"
                    };
                    let total_rows: u64 = guard.iter().map(|t| t.rows).sum();
                    let done_c = guard.iter().filter(|t| t.status == "done").count();
                    let fail_c = guard.iter().filter(|t| t.status == "failed").count();
                    let pjson = serde_json::to_string(&*guard).ok();
                    let _ = store::record_task_progress_snapshot(
                        &tid_for_events,
                        status,
                        total_rows,
                        done_c,
                        fail_c,
                        started_instant.elapsed().as_millis() as u64,
                        pjson.as_deref(),
                        now_ms(),
                    );
                }
            }

            if is_json || quiet {
                continue;
            }
            match e {
                Event::TableShardsPlanned { table, shards } => {
                    println!("* {table} 启动 {} 线程并行分片:", shards.len());
                    for s in shards {
                        println!("    分片#{}/{}: {}", s.index + 1, s.total, s.range);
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
                    println!(
                        "  {table} [#{}]: {:.1}% · {} 行, 游标 {}, {:.0} 行/s",
                        shard_index + 1,
                        percent,
                        total_rows,
                        cursor,
                        rows_per_sec
                    );
                }
                Event::ShardDone {
                    table,
                    shard_index,
                    rows,
                    elapsed_ms,
                } => {
                    println!(
                        "  ✓ {table} [#{}] 分片完成 {} 行, {}ms",
                        shard_index + 1,
                        rows,
                        elapsed_ms
                    );
                }
                Event::ShardFailed {
                    table,
                    shard_index,
                    error,
                } => {
                    println!("  ✗ {table} [#{}] 失败: {error}", shard_index + 1);
                }
                Event::BatchDone {
                    table,
                    total_rows,
                    cursor,
                    rows_per_sec,
                    ..
                } => {
                    println!("  {table}: {total_rows} 行, 游标 {cursor}, {rows_per_sec:.0} 行/s");
                }
                Event::TableDone {
                    table,
                    rows,
                    elapsed_ms,
                } => {
                    println!("✓ {table} 完成 {rows} 行, {elapsed_ms}ms");
                }
                Event::TableFailed { table, error } => {
                    println!("✗ {table} 失败: {error}");
                }
                Event::TableCreated { table, .. } => {
                    println!("+ 已创建目标表 {table}");
                }
                Event::Warning { table, message } => {
                    println!("! {table:?} {message}");
                }
                Event::TaskDone {
                    total_rows,
                    succeeded,
                    failed,
                    elapsed_ms,
                } => {
                    println!(
                        "\n任务完成: {total_rows} 行, 成功 {succeeded} 表, 失败 {failed} 表, {elapsed_ms}ms"
                    );
                }
                Event::Cancelled => println!("\n已取消"),
                Event::Log {
                    table,
                    level,
                    message,
                } => {
                    println!("[{level}] {table:?} {message}");
                }
                _ => {}
            }
        }
    });

    let result = engine::run_task(cfg, &report, sink, cancel, pause).await?;
    let _ = printer.await;
    ctrl_stop.cancel();

    let final_status = if result.cancelled {
        "cancelled"
    } else if result.failed > 0 && result.succeeded == 0 {
        "failed"
    } else {
        "done"
    };
    let final_err = if result.failed > 0 {
        Some(format!("{} 张表同步失败", result.failed))
    } else {
        None
    };
    let final_prog_json = {
        let mut guard = prog_state.write().unwrap();
        for ts in &result.tables {
            if let Some(t) = guard
                .iter_mut()
                .find(|t| t.table == ts.table || t.target_table == ts.table)
            {
                t.rows = ts.rows;
                t.cursor = ts.cursor.clone();
                t.status = ts.status.clone();
                t.error = ts.error.clone();
            }
        }
        serde_json::to_string(&*guard).ok()
    };
    let _ = store::record_task_finish_with_progress(
        &task_id,
        final_status,
        result.total_rows,
        result.succeeded,
        result.failed,
        result.elapsed_ms,
        now_ms(),
        final_err.as_deref(),
        final_prog_json.as_deref(),
    );

    if !quiet {
        if is_json {
            println!("{}", serde_json::to_string_pretty(&result)?);
        } else {
            println!(
                "\n最终: {} 行, {} 成功, {} 失败, {} 未完成(已取消), {}ms  (task_id={task_id})",
                result.total_rows,
                result.succeeded,
                result.failed,
                result.partial,
                result.elapsed_ms
            );
        }
    }
    if result.failed > 0 {
        std::process::exit(1);
    }
    Ok(())
}
