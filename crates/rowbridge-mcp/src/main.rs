//! RowBridge MCP Server 可执行入口（stdio 传输）。
//!
//! 注意：MCP stdio 协议独占 stdout 传输 JSON-RPC 2.0 消息，
//! 本进程内所有诊断信息只允许写入 stderr。

use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use rowbridge_core::{connections, store};
use rowbridge_mcp::{McpServer, ServerPolicy};

#[derive(Parser, Debug)]
#[command(
    name = "rowbridge-mcp",
    version,
    about = "RowBridge MySQL 同步引擎 MCP Server（stdio）"
)]
struct Args {
    /// 只读模式：仅开放数据源探测、预检与任务查询工具，禁用写入与控制操作
    #[arg(long, env = "ROWBRIDGE_MCP_READ_ONLY")]
    read_only: bool,

    /// 禁止清空目标表（拒绝任何 truncate_target=true 的同步请求）
    #[arg(long, env = "ROWBRIDGE_MCP_DISABLE_TRUNCATE")]
    disable_truncate: bool,

    /// 只允许使用 ~/.RowBridge/connections.json 中已保存的数据源，拒绝临时连接参数
    #[arg(long, env = "ROWBRIDGE_MCP_SAVED_CONNECTIONS_ONLY")]
    saved_connections_only: bool,

    /// sync_tables 非后台模式下的默认同步等待秒数（超时后自动转后台运行并返回 task_id）
    #[arg(
        long,
        env = "ROWBRIDGE_MCP_DEFAULT_WAIT_SECONDS",
        default_value_t = 30,
        value_parser = clap::value_parser!(u64).range(0..=300)
    )]
    default_wait_seconds: u64,

    /// 自定义数据与配置目录（默认 ~/.RowBridge，适配 Docker 挂卷与服务器目录）
    #[arg(long, env = "ROWBRIDGE_DATA_DIR")]
    data_dir: Option<PathBuf>,

    /// 内部参数：独立后台脱离进程执行同步任务（由 sync_tables detach=true 拉起）
    #[arg(long, hide = true)]
    run_detached_task: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();

    if let Some(dir) = &args.data_dir {
        std::env::set_var("ROWBRIDGE_DATA_DIR", dir);
    }

    if let Err(e) = connections::init() {
        eprintln!("[rowbridge-mcp] 初始化配置目录失败（继续启动）: {e}");
    }
    if let Err(e) = store::init() {
        eprintln!("[rowbridge-mcp] 初始化历史库失败（继续启动，历史记录不可用）: {e}");
    }

    if let Some(spec_path) = args.run_detached_task {
        if let Err(e) = rowbridge_mcp::tasks::run_detached_task_file(spec_path).await {
            eprintln!("[rowbridge-mcp] 脱离后台任务执行失败: {e}");
            std::process::exit(1);
        }
        return Ok(());
    }

    let policy = ServerPolicy {
        read_only: args.read_only,
        disable_truncate: args.disable_truncate,
        saved_connections_only: args.saved_connections_only,
        default_wait_seconds: args.default_wait_seconds,
    };

    let server = Arc::new(McpServer::new(policy));
    server.run_stdio().await?;
    Ok(())
}
