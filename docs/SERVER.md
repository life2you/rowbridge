# RowBridge Linux 服务器部署与使用指南（CLI + 本机 MCP）

RowBridge 核心引擎（`rowbridge-core`）与 MCP Server（`rowbridge-mcp`）完全不依赖 macOS/GUI，采用纯 Rust TLS（`rustls-ring`）与静态内嵌 SQLite（`rusqlite bundled`），提供 **Linux 静态二进制（amd64 / arm64）** 与 **多架构 Docker 镜像**，适合直接在内网 Linux 服务器本机高速同步 MySQL/MariaDB 数据。

---

## 1. 安装方式

### 方式 A：Linux 静态二进制一键安装（推荐，无 glibc 版本限制）

```bash
curl -fsSL https://raw.githubusercontent.com/life2you/rowbridge/main/scripts/install-linux.sh | bash
```

可指定版本或安装目录：

```bash
curl -fsSL https://raw.githubusercontent.com/life2you/rowbridge/main/scripts/install-linux.sh | \
  bash -s -- --version v0.10.0 --dir /usr/local/bin
```

安装完成后可直接使用 `rowbridge-cli` 与 `rowbridge-mcp`（默认配置与任务库目录为 `~/.RowBridge`，可通过 `ROWBRIDGE_DATA_DIR` 或 `--data-dir` 覆盖）。

### 方式 B：Docker / Docker Compose（`linux/amd64` + `linux/arm64`）

```bash
# 拉取预构建多架构镜像
docker pull ghcr.io/life2you/rowbridge:latest

# 或基于仓库自行构建
docker build -t rowbridge:local .
```

推荐复用仓库自带的 [deploy/docker-compose.yml](../deploy/docker-compose.yml)（默认 `network_mode: host` 且挂载 `./data:/data` 与 `./jobs:/jobs:ro`）：

```bash
docker compose -f deploy/docker-compose.yml run --rm rowbridge --version
```

---

## 2. 无界面完整工作流

### 第一步：安全录入数据源（不落命令历史）

```bash
# 通过环境变量传密码 + 开启只读保护（代码层强拦截任何写入）
export PROD_PASS='your-readonly-password'
rowbridge-cli connections add \
  --name 生产只读 --host 10.0.0.10 --port 3306 --user reader \
  --pass-env PROD_PASS --readonly

# 也支持 --pass-stdin
printf '%s' 'target-password' | rowbridge-cli connections add \
  --name AI服务5.7 --host 127.0.0.1 --port 3307 --user root --pass-stdin

# 测试连通性与查看脱敏列表
rowbridge-cli connections test 生产只读
rowbridge-cli connections list
```

### 第二步：表结构对比、索引寻界与预检

```bash
# 1. 只读深度对比结构差异（省略 --table 则对比整库）
rowbridge-cli --src-conn 生产只读 --dst-conn AI服务5.7 \
  diff --from erp --to erp --table orders --ignore-collation

# 2. 大表按业务条件同步前，先走索引低成本定位最小/最大主键（内置 EXPLAIN 拦截全表/全索引扫描）
rowbridge-cli --src-conn 生产只读 --json locate-pk \
  --schema erp --table orders \
  --filter "created_at >= '2026-11-01 00:00:00' AND created_at < '2026-11-08 00:00:00'"

# 3. 仅预检，查看预计行数与建表/补列 DDL（带入上一步得到的 start_id / end_id）
rowbridge-cli --src-conn 生产只读 --dst-conn AI服务5.7 \
  sync --from erp --to erp --table orders --start-id 1000000 --end-id 1050000 --dry-run
```

### 第三步：执行同步（支持脱离 SSH 后台跑 & 声明式任务文件）

```bash
# 1. 大表脱离 SSH 后台运行（关闭终端/断网不中断），支持限速与最新 N 条抽样
rowbridge-cli --src-conn 生产只读 --dst-conn AI服务5.7 \
  sync --from erp --to erp --table orders \
  --table-parallel 2 --max-rows-per-sec 5000 --batch-delay-ms 20 --detach

# 2. 使用声明式 JSON 任务文件（模板见 deploy/rowbridge-sync.example.json）
rowbridge-cli sync --config deploy/rowbridge-sync.example.json
```

### 第四步：跨进程查看进度、暂停/取消与断点续跑

所有通过 `rowbridge-cli`（含 `--detach`）与 `rowbridge-mcp` 发起的任务均共享 `$ROWBRIDGE_DATA_DIR/rowbridge.db`：

```bash
# 列出近期任务（自动检测异常退出的僵尸进程并标为 interrupted）
rowbridge-cli tasks list

# 查看逐表/分片实时进度与日志
rowbridge-cli tasks show <task_id>

# 跨进程暂停 / 恢复 / 取消正在运行的后台任务
rowbridge-cli tasks pause <task_id>
rowbridge-cli tasks resume <task_id>
rowbridge-cli tasks cancel <task_id>

# 对已中断/已取消/失败的任务一键断点续跑（强制 Resume 且禁用 TRUNCATE）
rowbridge-cli tasks resume-run <task_id> --detach
```

### 第五步：同步后只读数据一致性验收

```bash
rowbridge-cli --src-conn 生产只读 --dst-conn AI服务5.7 \
  verify --from erp --to erp --table orders --sample-size 20
```

---

## 3. 定时任务（Crontab 示例）

```cron
# 每小时 15 分按声明式配置增量追平（锁文件防重入，所有输出落日志）
15 * * * * ROWBRIDGE_DATA_DIR=/opt/rowbridge/data flock -n /tmp/rowbridge-erp.lock \
  /usr/local/bin/rowbridge-cli sync --config /opt/rowbridge/jobs/erp-resume.json \
  >> /var/log/rowbridge-erp.log 2>&1
```

---

## 4. 服务器本机接入 AI Agent（MCP stdio）

在 Linux 服务器上运行的 Claude Code / Codex / Pi 等 Agent 可直接配置本机 `rowbridge-mcp`（共享同一份 `ROWBRIDGE_DATA_DIR`）：

```json
{
  "mcpServers": {
    "rowbridge": {
      "command": "/usr/local/bin/rowbridge-mcp",
      "args": [
        "--saved-connections-only",
        "--disable-truncate",
        "--data-dir",
        "/opt/rowbridge/data"
      ]
    }
  }
}
```

如果使用 Docker 运行本机 MCP stdio：

```json
{
  "mcpServers": {
    "rowbridge": {
      "command": "docker",
      "args": [
        "run", "--rm", "-i", "--network=host",
        "-v", "/opt/rowbridge/data:/data",
        "--entrypoint", "rowbridge-mcp",
        "ghcr.io/life2you/rowbridge:latest",
        "--saved-connections-only",
        "--disable-truncate"
      ]
    }
  }
}
```
