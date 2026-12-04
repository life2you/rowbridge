# RowBridge

一个 macOS 端的 MySQL 数据同步工具。选中 A 库的若干表，按**单列整型主键分批**把数据搬到 B 库同名表；目标表不存在时按源表结构自动创建。

![同步完成](docs/screenshots/run-completed.png)

界面是「源 ← 传输条 → 目标」双栏：左边勾表，中间设参数并执行，右边实时看目标库状态。底部抽屉里放进度、预检、建表 DDL 和日志四个视角。

## 它解决的场景

- 把某几张表从一个库搬到另一个库（同实例跨库、跨实例都行）
- 目标端还没建表，不想手写 DDL
- 大表不想一次读进内存，也不想 `mysqldump` 全量重来
- 中断了想接着跑，而不是从头再来

## 核心设计

同步语句是：

```sql
SELECT `c1`,`c2` FROM `db_a`.`a`
WHERE `id` > ?          -- 游标
ORDER BY `id` ASC       -- 必须
LIMIT ?                 -- 必须
```

两个关键点：

**`ORDER BY id` 是正确性前提，不是优化。** 下一批的游标取「本批最后一行的 id」。如果返回顺序不按 id 递增（优化器换索引、覆盖索引扫描），最后一行就不是本批最大值，中间的行会被**静默跳过且不报错**。

**这个写法不是深分页。** `WHERE id > ? ORDER BY id LIMIT n` 走主键的有序范围扫描，O(1) 定位、无 filesort；`LIMIT 1000000, n` 要扫掉前面所有行。

写入用 UPSERT（`INSERT … ON DUPLICATE KEY UPDATE`），因此**任务可以随时中断重跑** —— 断点就是目标表的 `MAX(pk)`，不需要额外存进度。

## 功能

| 能力 | 说明 |
|---|---|
| 连接管理 | 数据源可命名保存，下拉直接切换；支持「只读保护」硬拦截（GUI / MCP / CLI 均禁止写入只读目标）；配置存 `~/.RowBridge/` |
| 库表浏览 | 库 → 表，显示主键、行数估算，不兼容的表置灰并说明原因 |
| 结构预检与 DDL 可视化 | 主键合法性、列兼容性、collation 差异、目标缺列、触发器；GUI 支持点击展开查看完整建表/补列 DDL、每一项改写明细并一键复制 |
| 表结构深度对比 | GUI「结构对比」、MCP `diff_schema` 与 `rowbridge-cli diff` 支持单表或整库只读比对列类型/长度收窄/可空/默认值/索引/触发器差异与建议 DDL |
| 自动建表 | `SHOW CREATE TABLE` → 改写 → 执行（支持 8.0→5.7 自动剥离 `INVISIBLE` / `CHECK` / `ENCRYPTION` 与 collation 降级） |
| 缺列自动补 | 目标表比源表少列时，开始同步前按实时结构 `ALTER TABLE ADD COLUMN`（列顺序对齐源表），可在高级选项关闭 |
| 分批同步与限速 | 自适应批大小、占位符上限、包大小预算、单行降级；支持 `latest_rows` 抽最近 N 条与 `max_rows_per_sec` / `batch_delay_ms` 源库限速 |
| 逐表游标 | 每张表可单独设全量/续传/自定义区间/最近 N 条，不设则跟随全局 |
| 多表/单表并行 | 可配表级并发（默认 2）与单表主键区间多线程分片 |
| 实时进度与跨进程管控 | 每表与分片行数/游标/速率，GUI「进行中」实时展示并可直接暂停/继续/取消 MCP 与 CLI 外部任务 |
| 断点续跑与僵尸治理 | 自动识别异常退出的进程并标为「已中断」，支持在界面「一键续跑」从目标 `MAX(id)` 继续 |
| 索引寻界 | `locate_pk_range`（MCP）与 `rowbridge-cli locate-pk` 先跑 `EXPLAIN` 拦截全表/全索引扫描，走覆盖索引低成本获取 `[min_id, max_id]` |
| 一致性核验 | `verify_sync`（MCP）与 `rowbridge-cli verify` 支持只读行数、`MIN/MAX(pk)` 与首尾采样逐列比对 |
| 任务历史 | SQLite 持久化任务摘要、逐表快照、续跑配置与日志（`~/.RowBridge/rowbridge.db`） |

### 逐表游标

各表主键范围常常差几个数量级，共用同一个自定义起点必然有表同步不到。
所以每张表可以单独设游标：

- **跟随全局**（默认）：用中间栏的全局设置
- **全量** / **续传**：与全局语义相同，但只对这一张表生效
- **自定义区间**：`pk > 起始` 且 `pk <= 结束`，可只填一头表示不限

中间区是一张批次表，能一屏看到所有表的源 MAX、模式、区间和预计行数。
顶部有批量设置条，可一次给多张表套同一区间。点表名进详情页，会主动提示
「结束 id 小于源 MAX，区间之后的行不会被同步」这类风险。

**结束游标是下推到 SQL 的 `WHERE pk <= ?` 的**，不是写完一批后再判断 ——
否则最后一批会整批超额写入，最多多出 `batch_size - 1` 行。

## 首版明确不做

- **不做 DELETE 同步**：目标端多出的行保留
- **不做 DDL 变更同步**：目标表已存在时只补数据，不 `ALTER`
- **不支持无主键 / 复合主键 / 非整型主键**：界面上置灰并说明原因
- **不做 CDC**：是一次性任务，不读 binlog
- **不做表名映射**：同名进同名出
- 只支持 MySQL（含 MariaDB 兼容）

## 自动建表做了什么改写

`SHOW CREATE TABLE` 的输出**不能直接执行**，否则会出问题：

| 改写 | 原因 |
|---|---|
| 表名替换为目标限定名 | — |
| 删掉 `AUTO_INCREMENT=12345` | 否则目标表从源表当前值起跳，主键留大段空洞 |
| 删掉外键约束（可关） | 被引用表可能还没建，直接报 1215/1824 |
| collation 降级（可关） | 8.0 的 `utf8mb4_0900_ai_ci` 在 5.7/MariaDB 上建表失败 |
| MySQL 5.7 语法兼容（`compat_57_ddl`，默认开） | 自动剥离 8.0 专属的 `/*!80023 INVISIBLE */` / `INVISIBLE`、表级 `CONSTRAINT ... CHECK (...)` 与 `/*!80016 ENCRYPTION=... */` 提示 |

其余无法安全自动改写的 8.0 语法（如函数索引、`DEFAULT (expr)`）会检测并给出清晰告警。

## 最小权限

```sql
-- 源端
GRANT SELECT ON db_a.* TO 'user'@'%';
-- 目标端（需要自动建表和建库时）
GRANT SELECT, INSERT, UPDATE, CREATE ON db_b.* TO 'user'@'host';
```

## 配置存放位置

```
~/.RowBridge/
├── connections.json   # 数据源（主机/端口/用户名），可直接编辑或备份
└── rowbridge.db       # 任务历史与日志
```

密码**和配置放在一起**，也在 `connections.json` 里（用户明确要求，不走钥匙串——每次弹授权框太烦）。文件权限 700，只有你本人可读。可以手工改、可以纳入你自己的备份：

```json
{
  "connections": [
    {
      "id": "conn_1792488333305_qcaq8",
      "name": "生产库只读",
      "host": "10.0.0.8",
      "port": 3306,
      "username": "reader",
      "password": "your-password",
      "use_tls": false,
      "readonly": true,
      "last_schema": "orders"
    }
  ]
}
```

应用启动时**不会自动连接**，需要在下拉里选一个数据源。

### 管理数据源

点顶栏「数据源」进入管理面板：

- **添加**：左上角「+ 添加」，填完点「测试连接」确认通了再保存
- **编辑**：点左侧任意一条，改完点「保存修改」（保存后仍停留在编辑态，方便连续调整）
- **删除**：列表右侧「删除」，会二次确认，同时清掉钥匙串里的密码

也可以从任意一侧的连接下拉里选「＋ 管理数据源…」直接跳转。
左下方那个路径可以点，直接在 Finder 里打开配置目录。

## 安装

### macOS 桌面版（含 CLI & MCP）

```bash
# Homebrew（推荐，同时安装 RowBridge.app、rowbridge-cli 与 rowbridge-mcp）
brew install --cask life2you/tap/rowbridge

# 或直接下载 dmg
# https://github.com/life2you/rowbridge/releases
```

未做 Apple 开发者签名，若首次启动提示「已损坏」：

```bash
xattr -cr /Applications/RowBridge.app
```

### Linux 服务器版（静态二进制 / Docker，含 CLI & 本机 MCP）

```bash
# 方式 1：一键安装静态二进制（amd64 / arm64，无 glibc 版本依赖）
curl -fsSL https://raw.githubusercontent.com/life2you/rowbridge/main/scripts/install-linux.sh | bash

# 方式 2：Docker 多架构镜像
docker pull ghcr.io/life2you/rowbridge:latest
```

完整服务器部署、声明式任务文件、`--detach` 脱离 SSH 后台跑与 Crontab 示例见 [docs/SERVER.md](docs/SERVER.md)。

## 开发

需要 Rust 1.88+、Xcode Command Line Tools（不再需要 Node，界面是原生的）。

```bash
# 调试运行
cargo run -p rowbridge-gpui

# 打成 .app（Dock 图标和名称正常），产物在 dist-gpui/RowBridge.app
./scripts/bundle-gpui.sh --release
./scripts/bundle-gpui.sh --release --install   # 顺带装到 /Applications/RowBridge.app
```

界面用 Rust + GPUI（gpui-kit）写，不含 WebView；`release.yml` 发的也是这个原生版本。
详见 [docs/GPUI.md](docs/GPUI.md)。

`src-tauri/` 是早期的 Tauri + React 界面，源码保留但已不再随发布构建。

### 引擎可以脱离 UI 单独跑

引擎在 `crates/rowbridge-core`，不依赖 Tauri。UI 只是它的外壳。

```bash
cargo build -p rowbridge-core --bins

# 列出库
./target/debug/rowbridge-cli --src-host 127.0.0.1 --src-port 3306 \
  --src-user root --src-pass secret schemas

# 只预检，看建表语句
./target/debug/rowbridge-cli ... sync --from db_a --to db_b --table a --dry-run

# 真的同步，4 表并行
./target/debug/rowbridge-cli ... sync --from db_a --to db_b \
  --table a --table b --table c --table d --parallel 4

# 断点续跑
./target/debug/rowbridge-cli ... sync --from db_a --to db_b --table big --cursor resume

# 仅抽最新 5000 行并限速保护源库（同时落库到 rowbridge.db，可在 GUI 中实时观测和暂停/取消）
./target/debug/rowbridge-cli ... sync --from db_a --to db_b --table orders \
  --latest-rows 5000 --max-rows-per-sec 2000 --batch-delay-ms 50

# 同步后只读数据核验（行数 + PK 边界 + 首尾采样逐列比对）
./target/debug/rowbridge-cli ... verify --from db_a --to db_b --table orders --sample-size 20

# 源/目标表结构深度对比（省略 --table 则对比整库，可加 --fail-on-diff 供 CI 使用）
./target/debug/rowbridge-cli ... diff --from db_a --to db_b --table orders
```

### MCP Server（供 AI Agent 调用）

项目内置独立的 MCP stdio 服务端 `rowbridge-mcp`（位于 `crates/rowbridge-mcp`），提供 14 个工具供 Antigravity、Claude Code、Codex、Pi、Cursor 等 Agent 客户端调用数据源探测、走索引定位主键边界（`locate_pk_range`）、结构对比（`diff_schema`）、只读预检、表结构同步、分批数据同步（支持脱离会话后台跑与源库限速）、同步后核验及跨进程任务管控。

```bash
# 构建 MCP Server
cargo build -p rowbridge-mcp --release

# 随 .app 一起打包时会自动产出 RowBridge.app/Contents/MacOS/{rowbridge-mcp,rowbridge-cli}
./scripts/bundle-gpui.sh --release --install
```

MCP 客户端配置示例（推荐开启 `--saved-connections-only` 与 `--disable-truncate`）：

```json
{
  "mcpServers": {
    "rowbridge": {
      "command": "/Applications/RowBridge.app/Contents/MacOS/rowbridge-mcp",
      "args": ["--saved-connections-only", "--disable-truncate"]
    }
  }
}
```

完整工具清单、安全参数与逐表配置示例见 [docs/MCP.md](docs/MCP.md)。

### 测试

```bash
cargo test -p rowbridge-core     # 单元测试
./tests/e2e/run.sh               # 端到端，需要 Docker
```

e2e 会起两个 MySQL 容器（3307/3308），覆盖 26 项断言：主键空洞、负数主键、`u64::MAX`、全数据类型逐列指纹比对、10000 行按 137 分批、自适应批大小回归、UPSERT 幂等、断点续跑、不支持主键的拦截、外键剥离、并行、同实例跨库。

## 打包

`npm run tauri build` 在部分环境会卡在 Tauri 自带的 `bundle_dmg.sh`（它用 Finder 的 AppleScript 摆图标，无 GUI 会话时会超时）。`.app` 本身没问题，直接生成 dmg 即可：

```bash
npm run tauri build -- --no-bundle
STAGE=$(mktemp -d)
cp -R target/release/bundle/macos/RowBridge.app "$STAGE/"
ln -s /Applications "$STAGE/Applications"
hdiutil create -volname RowBridge -srcfolder "$STAGE" -ov -format UDZO \
  target/release/RowBridge_aarch64.dmg
```

## 已知限制

- 不是一致性快照：每批独立读，同步期间的并发写入会造成个别行新旧混合。低峰期搬家够用；需要 snapshot 请用 `START TRANSACTION WITH CONSISTENT SNAPSHOT`，但代价是长事务和 undo 膨胀。
- dmg 未签名，首次打开需右键 → 打开。
- 目标表有触发器时，行数可能不符（预检会警告）。

## 许可

MIT
