//! RowBridge 命令行入口。
//!
//! 引擎可以脱离 UI 单独跑，支持命令行人机交互，
//! 也支持通过 --json 供脚本或调用方结构化解析。

use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::{Parser, Subcommand};
use rowbridge_core::config::{ConnConfig, CursorStart, TableTaskConfig, TaskConfig, TaskOptions};
use rowbridge_core::engine::{self, Event, EventSink, PauseController};
use rowbridge_core::store::{
    self, ResumeTaskConfig, StoreShardProgress, StoreTableProgress, TaskStartMeta,
};
use rowbridge_core::verify::{self, VerifyTableSpec};
use rowbridge_core::{connections, introspect, preflight};
use tokio_util::sync::CancellationToken;

#[derive(Parser, Debug)]
#[command(name = "rowbridge-cli", version, about = "RowBridge 同步引擎 CLI")]
struct Cli {
    /// 机器友好的纯 JSON 输出（适合 Agent 或脚本调用）
    #[arg(long, global = true)]
    json: bool,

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

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// 列出所有已保存的数据源
    Connections,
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
    /// 仅同步表结构（自动建库、建表、补齐新增列，不搬运数据）
    Schema {
        #[arg(long)]
        from: String,
        #[arg(long)]
        to: String,
        #[arg(long = "table", required = true)]
        tables: Vec<String>,
    },
    /// 预检 + 同步
    Sync {
        #[arg(long)]
        from: String,
        #[arg(long)]
        to: String,
        #[arg(long = "table", required = true)]
        tables: Vec<String>,
        #[arg(long, default_value_t = 1000)]
        batch: usize,
        #[arg(long, default_value_t = 1)]
        parallel: usize,
        /// 单表主键分片并行线程数（默认 1，即单线程）
        #[arg(long, default_value_t = 1)]
        table_parallel: usize,
        /// 游标起点: full | resume
        #[arg(long, default_value = "full")]
        cursor: String,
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
        #[arg(long, default_value_t = 0)]
        batch_delay_ms: u64,
        #[arg(long)]
        dry_run: bool,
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
        #[arg(long)]
        to: String,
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
}

fn conn(host: &str, port: u16, user: &str, pass: &str, schema: Option<String>) -> ConnConfig {
    ConnConfig {
        host: host.to_string(),
        port,
        username: user.to_string(),
        password: pass.to_string(),
        schema,
        use_tls: false,
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

struct CliConnMeta {
    config: ConnConfig,
    saved_id: Option<String>,
    name: String,
    readonly: bool,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    if matches!(cli.cmd, Cmd::Connections) {
        let conns = connections::list().unwrap_or_default();
        if cli.json {
            let summaries: Vec<_> = conns.iter().map(|c| c.safe_summary()).collect();
            println!("{}", serde_json::to_string_pretty(&summaries)?);
        } else {
            for c in conns {
                let ro = if c.readonly { " [只读]" } else { "" };
                println!(
                    "{}\t{}{}\t{}:{}\t{}",
                    c.id, c.name, ro, c.host, c.port, c.username
                );
            }
        }
        return Ok(());
    }

    let src_meta = if let Some(name) = &cli.src_conn {
        let saved = connections::find(name)
            .ok_or_else(|| format!("未找到名为 '{name}' 的源数据源配置"))?;
        CliConnMeta {
            config: saved.to_conn_config(None),
            saved_id: Some(saved.id),
            name: saved.name,
            readonly: saved.readonly,
        }
    } else {
        let cfg = conn(
            &cli.src_host,
            cli.src_port,
            &cli.src_user,
            &cli.src_pass,
            None,
        );
        let name = format!("{}:{}", cfg.host, cfg.port);
        CliConnMeta {
            config: cfg,
            saved_id: None,
            name,
            readonly: false,
        }
    };

    let dst_meta = if let Some(name) = &cli.dst_conn {
        let saved = connections::find(name)
            .ok_or_else(|| format!("未找到名为 '{name}' 的目标数据源配置"))?;
        CliConnMeta {
            config: saved.to_conn_config(None),
            saved_id: Some(saved.id),
            name: saved.name,
            readonly: saved.readonly,
        }
    } else {
        let cfg = conn(
            &cli.dst_host,
            cli.dst_port,
            &cli.dst_user,
            &cli.dst_pass,
            None,
        );
        let name = format!("{}:{}", cfg.host, cfg.port);
        CliConnMeta {
            config: cfg,
            saved_id: None,
            name,
            readonly: false,
        }
    };

    let src = src_meta.config.clone();
    let dst = dst_meta.config.clone();

    match cli.cmd {
        Cmd::Connections => unreachable!(),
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
                println!("PK: {:?}", d.primary_key);
                for col in &d.columns {
                    println!(
                        "  {} {} nullable={} extra={}",
                        col.name, col.column_type, col.is_nullable, col.extra
                    );
                }
                match d.pk_column() {
                    Ok(c) => println!("可同步，主键 {}", c.name),
                    Err(e) => println!("不可同步: {e}"),
                }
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
            let tasks: Vec<TableTaskConfig> = tables
                .iter()
                .map(|t| TableTaskConfig {
                    table: t.clone(),
                    src_schema: from.clone(),
                    dst_schema: to.clone(),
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
            let specs: Vec<VerifyTableSpec> = tables
                .iter()
                .map(|t| VerifyTableSpec {
                    src_schema: from.clone(),
                    table: t.clone(),
                    dst_schema: to.clone(),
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
        Cmd::Sync {
            from,
            to,
            tables,
            batch,
            parallel,
            table_parallel,
            cursor,
            truncate,
            end_id,
            start_id,
            filter,
            latest_rows,
            max_rows_per_sec,
            batch_delay_ms,
            dry_run,
            no_adaptive,
            disable_foreign_key_checks,
            relax_sql_mode,
        } => {
            if !dry_run && dst_meta.readonly {
                return Err(format!(
                    "目标数据源 '{}' 已开启只读保护 (readonly=true)，禁止写入",
                    dst_meta.name
                )
                .into());
            }
            let tasks: Vec<TableTaskConfig> = tables
                .iter()
                .map(|t| TableTaskConfig {
                    table: t.clone(),
                    src_schema: from.clone(),
                    dst_schema: to.clone(),
                    filter: filter.clone(),
                    ..Default::default()
                })
                .collect();

            let options = TaskOptions {
                parallelism: parallel,
                table_parallelism: table_parallel.max(1),
                batch_size: batch,
                adaptive_batch: !no_adaptive,
                cursor_start: if start_id.is_some() {
                    CursorStart::Custom
                } else if cursor == "resume" {
                    CursorStart::Resume
                } else {
                    CursorStart::Full
                },
                truncate_target: truncate,
                end_id,
                start_id,
                disable_foreign_key_checks,
                relax_sql_mode,
                continue_on_error: true,
                latest_rows,
                max_rows_per_sec,
                batch_delay_ms,
                ..Default::default()
            };

            let mut sc = mysql_async::Conn::new(src.to_url()?).await?;
            let mut dc = mysql_async::Conn::new(dst.to_url()?).await?;
            let same = preflight::same_instance(&src, &dst);
            let report = preflight::run(&mut sc, &mut dc, &tasks, &options, same).await?;

            if dry_run {
                if cli.json {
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
                if cli.json {
                    eprintln!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    println!("\n存在阻塞项，终止。");
                }
                std::process::exit(1);
            }

            let _ = store::init();
            let started_at_ms = now_ms();
            let started_instant = Instant::now();
            let task_id = format!("cli_task_{}_{}", started_at_ms / 1000, std::process::id());
            let store_src = format!("{}:{}/{}", src.host, src.port, from);
            let store_dst = format!("{}:{}/{}", dst.host, dst.port, to);

            let initial_prog: Vec<StoreTableProgress> = report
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
                .collect();
            let prog_state = Arc::new(RwLock::new(initial_prog.clone()));
            let initial_prog_json = serde_json::to_string(&initial_prog).ok();
            let resume_json = if src_meta.saved_id.is_some() && dst_meta.saved_id.is_some() {
                serde_json::to_string(&ResumeTaskConfig {
                    src_conn_id: src_meta.saved_id.clone(),
                    dst_conn_id: dst_meta.saved_id.clone(),
                    source_schema: from.clone(),
                    target_schema: to.clone(),
                    tables: tasks.clone(),
                    options: options.clone(),
                })
                .ok()
            } else {
                None
            };
            let _ = store::record_task_start_meta(&TaskStartMeta {
                id: &task_id,
                src: &store_src,
                dst: &store_dst,
                src_name: &src_meta.name,
                dst_name: &dst_meta.name,
                status: "running",
                started_at: started_at_ms,
                trigger_source: "cli",
                pid: Some(std::process::id()),
                progress_json: initial_prog_json.as_deref(),
                resume_config_json: resume_json.as_deref(),
            });

            let cfg = TaskConfig {
                source: src,
                target: dst,
                tables: tasks,
                options,
            };

            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let sink = EventSink::new(tx);
            let cancel = CancellationToken::new();
            let pause = PauseController::new();

            // Ctrl-C 优雅取消
            {
                let cancel = cancel.clone();
                let pause = pause.clone();
                tokio::spawn(async move {
                    if tokio::signal::ctrl_c().await.is_ok() {
                        eprintln!("\n收到中断信号，正在停止…（再按一次强制退出）");
                        cancel.cancel();
                        pause.resume();
                        if tokio::signal::ctrl_c().await.is_ok() {
                            std::process::exit(130);
                        }
                    }
                });
            }

            // 监听来自 RowBridge.app「进行中」下发的跨进程控制指令（pause/resume/cancel）
            let ctrl_stop = CancellationToken::new();
            {
                let ctrl_stop = ctrl_stop.clone();
                let cancel = cancel.clone();
                let pause = pause.clone();
                let tid = task_id.clone();
                let prog_state = Arc::clone(&prog_state);
                tokio::spawn(async move {
                    let mut ticks: u32 = 0;
                    loop {
                        tokio::select! {
                            _ = ctrl_stop.cancelled() => break,
                            _ = tokio::time::sleep(Duration::from_millis(300)) => {}
                        }
                        if let Ok(Some(cmd)) = store::take_control_cmd(&tid) {
                            match cmd.as_str() {
                                "pause" => {
                                    pause.pause();
                                    let _ = store::append_log(&tid, now_ms(), "info", None, "已通过外部控制暂停任务");
                                }
                                "resume" => {
                                    pause.resume();
                                    let _ = store::append_log(&tid, now_ms(), "info", None, "已通过外部控制恢复任务");
                                }
                                "cancel" => {
                                    cancel.cancel();
                                    pause.resume();
                                    let _ = store::append_log(&tid, now_ms(), "warn", None, "已通过外部控制请求取消任务");
                                }
                                _ => {}
                            }
                        }
                        ticks = ticks.wrapping_add(1);
                        if ticks.is_multiple_of(7) {
                            let status = if pause.is_paused() { "paused" } else { "running" };
                            let (total_rows, done_c, fail_c, pjson) = {
                                let guard = prog_state.read().unwrap();
                                (
                                    guard.iter().map(|t| t.rows).sum::<u64>(),
                                    guard.iter().filter(|t| t.status == "done").count(),
                                    guard.iter().filter(|t| t.status == "failed").count(),
                                    serde_json::to_string(&*guard).ok(),
                                )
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

            let is_json = cli.json;
            let tid_for_events = task_id.clone();
            let prog_for_events = Arc::clone(&prog_state);
            let pause_for_events = pause.clone();
            let printer = tokio::spawn(async move {
                let mut last_flush = Instant::now()
                    .checked_sub(Duration::from_secs(1))
                    .unwrap_or_else(Instant::now);
                while let Some(e) = rx.recv().await {
                    let is_batch =
                        matches!(e, Event::BatchDone { .. } | Event::ShardBatchDone { .. });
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
                                    if let Some(sp) =
                                        t.shards.iter_mut().find(|s| s.index == *shard_index)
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
                                    if let Some(sp) =
                                        t.shards.iter_mut().find(|s| s.index == *shard_index)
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

                    if is_json {
                        continue;
                    }
                    match e {
                        Event::BatchDone {
                            table,
                            total_rows,
                            cursor,
                            rows_per_sec,
                            ..
                        } => {
                            println!(
                                "  {table}: {total_rows} 行, 游标 {cursor}, {rows_per_sec:.0} 行/s"
                            );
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

            if cli.json {
                println!("{}", serde_json::to_string_pretty(&result)?);
            } else {
                println!(
                    "\n最终: {} 行, {} 成功, {} 失败, {} 未完成(已取消), {}ms",
                    result.total_rows,
                    result.succeeded,
                    result.failed,
                    result.partial,
                    result.elapsed_ms
                );
            }
            if result.failed > 0 {
                std::process::exit(1);
            }
        }
    }

    Ok(())
}
