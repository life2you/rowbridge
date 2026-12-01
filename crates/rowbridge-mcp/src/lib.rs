//! RowBridge MCP Server 库入口。
//!
//! 将 `rowbridge-core` 的 MySQL 数据与表结构同步引擎暴露为标准 MCP（stdio JSON-RPC 2.0）工具集，
//! 供 AI Agent 安全、结构化地执行数据源探测、预检、表结构同步、分批数据同步与任务进度管控。

pub mod conn;
pub mod protocol;
pub mod server;
pub mod tasks;
pub mod tools;

pub use server::McpServer;
pub use tools::ServerPolicy;
