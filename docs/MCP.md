# RowBridge MCP Server

`rowbridge-mcp` 是基于 `rowbridge-core` 的原生 **Model Context Protocol (MCP)** stdio 服务端（兼容 `2024-11-05`、`2025-03-26`、`2025-06-18`），让 AI Agent（Antigravity、Claude Code、Claude Desktop、Cursor 等）可以安全、结构化地完成 MySQL/MariaDB 探测、预检、表结构同步、分批数据同步与任务进度管控。

## 核心特点

- **免暴露密码 & 只读连接硬防护**：直接按数据源名称或 ID 复用 `~/.RowBridge/connections.json`，`list_connections` 仅返回脱敏摘要；被标记为 `readonly: true` 的数据源（如生产只读库）在代码层强拦截，严禁作为 `target` 写入或同步结构。
- **先预检后执行 & 同步后核验**：`sync_tables` 启动前强制执行只读预检，发现阻塞错误（无单列整型主键、同物理表同步、缺列冲突、目标只读等）直接拦截；同步完成后可用 `verify_sync` 做只读一致性核验（行数 + PK 边界 + 首尾采样逐列比对）。
- **小表直出 / 大表不超时 / 脱离会话后台跑**：`sync_tables` 默认在 `wait_seconds`（默认 30s）内同步等待并返回完整报告；大表可设 `background: true` 或 `detach: true`（拉起独立后台子进程，关闭 Agent 会话不中断同步）。支持 `latest_rows` 快速抽最近 N 条与 `max_rows_per_sec` / `batch_delay_ms` 源库限速保护。
- **全量进度与 GUI 双向协同**：MCP / CLI 发起的同步任务自动将逐表/分片实时进度、展示名、心跳与脱敏续跑配置落库到 `~/.RowBridge/rowbridge.db`，可在 `RowBridge.app`「进行中」面板实时查看各表进度并**直接暂停/继续/取消**外部任务，异常中断的任务支持自动标为「已中断」并**一键断点续跑**。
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
| `--data-dir <PATH>` | `ROWBRIDGE_DATA_DIR` | `~/.RowBridge` | 自定义配置与任务历史库目录（适配 Linux 服务器与 Docker 挂卷 `/data`） |

## 工具列表（14 个）

| 工具 | 只读 | 说明 |
|---|---|---|
| `list_connections` | 是 | 列出 `~/.RowBridge/connections.json` 中已保存的数据源（脱敏，无密码，含 `readonly` 标记） |
| `test_connection` | 是 | 测试连接连通性，返回数据库版本、MariaDB 标识、库数与 `max_allowed_packet` |
| `list_schemas` | 是 | 列出非系统库与默认字符集/排序规则 |
| `list_tables` | 是 | 列出表清单、估算行数、主键与可同步性（支持 `search`、`only_syncable`、`limit`） |
| `describe_table` | 是 | 查看表完整列定义、主键、索引、触发器与可同步性诊断 |
| `locate_pk_range` | 是 | 低成本走索引定位最小/最大主键 ID：先跑 `EXPLAIN` 硬拦截全表扫描（`type=ALL`）、全索引扫描（`type=index`）及超大扫描，优先走 InnoDB 覆盖索引返回 `[min_id, max_id]` 与可直接复用的 `sync_tables` 参数模板 |
| `diff_schema` | 是 | 深度对比源/目标表结构差异（缺表/多表、列类型与长度收窄、可空性、默认值、Extra、Collation、索引及触发器），自动输出适配目标版本的建议建表/补列 DDL；支持单表或整库对比 |
| `preflight_sync` | 是 | 对一批表做只读预检：校验兼容性、目标只读防护、预计行数、建表/补列 DDL 与 `latest_rows` 起点推导 |
| `sync_schema` | 否 | 纯 DDL 同步：自动建库、建表、已有表补齐缺失列（不搬运数据），自动应用 8.0→5.7 兼容改写 |
| `sync_tables` | 否 | 按主键分批同步数据，支持逐表覆盖、`latest_rows`、源库限速（`max_rows_per_sec`/`batch_delay_ms`）、多线程分片、`background` 与 `detach` 脱离进程执行 |
| `verify_sync` | 是 | 同步后只读数据核验：对比源/目标表行数、`MIN/MAX(pk)` 与首尾确定性采样行的逐列值（绝不使用 `ORDER BY RAND()`） |
| `list_sync_tasks` | 是 | 列出当前 MCP 会话任务 + `~/.RowBridge/rowbridge.db` 历史任务（自动识别异常退出的僵尸任务并标记 `interrupted`） |
| `get_sync_task` | 是 | 查询实时进度（逐表行数/游标/速率/分片进度，支持进程内与脱离后台进程）或历史任务摘要与日志 |
| `control_sync_task` | 否 | 控制活跃任务：`pause` / `resume` / `cancel`（支持本进程任务及跨进程脱离/CLI 任务） |

## 工具入参示例

### 0. 低成本走索引定位大表最小/最大主键（大表按条件同步前必跑）

```json
{
  "connection": "生产只读",
  "schema": "erp",
  "table": "orders",
  "filter": "created_at >= '2026-11-01 00:00:00' AND created_at < '2026-11-08 00:00:00'",
  "max_explain_rows": 500000
}
```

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

### 2. 大表脱离会话后台同步 + 源库限速 + 最近 N 条抽样

```json
{
  "source": "测试源库",
  "target": "本地开发库",
  "source_schema": "shop",
  "tables": [
    { "table": "orders", "latest_rows": 50000, "table_parallelism": 2 }
  ],
  "options": {
    "max_rows_per_sec": 5000,
    "batch_delay_ms": 50,
    "compat_57_ddl": true
  },
  "detach": true
}
```

随后按需调用：
- `get_sync_task({ "task_id": "mcp_task_..." })` 查看各表实时行数、游标、速率、分片进度与日志（也可在 `RowBridge.app`「进行中」直接观察与暂停/取消）；
- `control_sync_task({ "task_id": "mcp_task_...", "action": "pause" | "resume" | "cancel" })` 跨进程控制任务；
- `verify_sync({ "source": "测试源库", "target": "本地开发库", "source_schema": "shop", "tables": ["orders"], "sample_size": 20 })` 在同步完成后做只读一致性校验。
