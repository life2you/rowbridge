# RowBridge MCP Server

`rowbridge-mcp` 是基于 `rowbridge-core` 的原生 **Model Context Protocol (MCP)** stdio 服务端（兼容 `2024-11-05`、`2025-03-26`、`2025-06-18`），让 AI Agent（Antigravity、Claude Code、Claude Desktop、Cursor 等）可以安全、结构化地完成 MySQL/MariaDB 探测、预检、表结构同步、分批数据同步与任务进度管控。

## 核心特点

- **免暴露密码**：直接按数据源名称或 ID 复用 `~/.RowBridge/connections.json`，`list_connections` 仅返回脱敏摘要，密码不进入模型上下文。
- **先预检后执行**：`sync_tables` 启动前强制执行只读预检，发现阻塞错误（无单列整型主键、同物理表同步、缺列冲突等）直接拦截并返回完整预检报告。
- **小表直出 / 大表不超时**：`sync_tables` 默认在 `wait_seconds`（默认 30s）内同步等待并返回完整报告；超时或显式设置 `background: true` 时自动保持后台运行，返回 `task_id` 供 `get_sync_task` 查询进度、`control_sync_task` 暂停/继续/取消。客户端提供 `_meta.progressToken` 时同步推送 `notifications/progress`。
- **历史记录与 GUI 互通**：MCP 发起的同步任务自动落库到 `~/.RowBridge/rowbridge.db`，可在 `RowBridge.app` 历史面板回看，Agent 也可查询历史任务与日志。
- **可配置安全策略**：支持 `--read-only`、`--disable-truncate`、`--saved-connections-only`。

## 构建与安装

```bash
# 方式 1：单独构建 release 二进制（产物位于 target/release/rowbridge-mcp）
cargo build -p rowbridge-mcp --release

# 方式 2：随 RowBridge.app 一并打包（位于 RowBridge.app/Contents/MacOS/rowbridge-mcp）
./scripts/bundle-gpui.sh --release --install

# 方式 3：通过 Homebrew Cask 安装（发版后会自动把 rowbridge-mcp 链接到 PATH）
brew install --cask life2you/tap/rowbridge
```

## MCP 客户端配置示例

将以下配置加入你的 MCP 客户端（如 Antigravity `mcp_config.json`、Claude Desktop `claude_desktop_config.json`、Cursor `.cursor/mcp.json` 等）：

```json
{
  "mcpServers": {
    "rowbridge": {
      "command": "/Applications/RowBridge.app/Contents/MacOS/rowbridge-mcp",
      "args": [
        "--saved-connections-only",
        "--disable-truncate"
      ]
    }
  }
}
```

如果通过 Homebrew 安装（已在 `PATH`）或使用本地构建产物，可将 `command` 改为 `"rowbridge-mcp"` 或 `"/path/to/rowbridge/target/release/rowbridge-mcp"`。

### 启动参数（均支持环境变量）

| 参数 | 环境变量 | 默认值 | 说明 |
|---|---|---|---|
| `--read-only` | `ROWBRIDGE_MCP_READ_ONLY` | `false` | 只读模式：隐藏并拦截 `sync_schema` / `sync_tables` / `control_sync_task` |
| `--disable-truncate` | `ROWBRIDGE_MCP_DISABLE_TRUNCATE` | `false` | 禁止 `truncate_target=true` 清空目标表操作 |
| `--saved-connections-only` | `ROWBRIDGE_MCP_SAVED_CONNECTIONS_ONLY` | `false` | 只允许引用 `~/.RowBridge/connections.json` 中已保存的数据源 |
| `--default-wait-seconds <N>` | `ROWBRIDGE_MCP_DEFAULT_WAIT_SECONDS` | `30` | `sync_tables` 非后台模式默认等待秒数（`0..=300`），超时自动转后台 |

## 工具列表

| 工具 | 只读 | 说明 |
|---|---|---|
| `list_connections` | 是 | 列出 `~/.RowBridge/connections.json` 中已保存的数据源（脱敏，无密码） |
| `test_connection` | 是 | 测试连接连通性，返回数据库版本、MariaDB 标识、库数与 `max_allowed_packet` |
| `list_schemas` | 是 | 列出非系统库与默认字符集/排序规则 |
| `list_tables` | 是 | 列出表清单、估算行数、主键与可同步性（支持 `search`、`only_syncable`、`limit`） |
| `describe_table` | 是 | 查看表完整列定义、主键、索引、触发器与可同步性诊断 |
| `preflight_sync` | 是 | 对一批表做只读预检：校验兼容性、预计行数、建表/补列 DDL |
| `sync_schema` | 否 | 纯 DDL 同步：自动建库、建表、已有表补齐缺失列（不搬运数据） |
| `sync_tables` | 否 | 按主键分批同步数据，支持逐表覆盖配置、多线程主键分片、后台执行与超时转后台 |
| `list_sync_tasks` | 是 | 列出当前 MCP 会话任务 + `~/.RowBridge/rowbridge.db` 历史任务 |
| `get_sync_task` | 是 | 查询实时进度（逐表行数/游标/速率/分片进度）或历史任务摘要与日志 |
| `control_sync_task` | 否 | 控制当前会话中的活跃任务：`pause` / `resume` / `cancel` |

## 工具入参示例

### 1. 预检（同时支持简单表名与逐表独立配置）

```json
{
  "source": "测试源库",
  "target": "本地开发库",
  "source_schema": "shop",
  "target_schema": "shop_local",
  "tables": [
    "users",
    {
      "table": "orders",
      "dst_table": "orders",
      "start_id": "100000",
      "end_id": "200000",
      "filter": "status = 1",
      "table_parallelism": 4
    }
  ],
  "options": {
    "parallelism": 2,
    "cursor_start": "resume",
    "write_mode": "upsert"
  }
}
```

### 2. 大表后台同步与轮询

调用 `sync_tables` 时设置 `"background": true`（或等待超过 `wait_seconds`），会立即返回 `task_id`：

```json
{
  "source": "测试源库",
  "target": "本地开发库",
  "source_schema": "shop",
  "tables": [{ "table": "orders", "table_parallelism": 4 }],
  "background": true
}
```

随后按需调用：
- `get_sync_task({ "task_id": "mcp_task_..." })` 查看各表实时行数、游标、速率和日志；
- `control_sync_task({ "task_id": "mcp_task_...", "action": "pause" | "resume" | "cancel" })` 控制任务。
