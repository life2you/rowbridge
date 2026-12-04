//! MCP 工具定义、参数解析校验与核心业务逻辑执行。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use rowbridge_core::config::{ConnConfig, CursorStart, TableTaskConfig, TaskConfig, TaskOptions, WriteMode};
use rowbridge_core::connections;
use rowbridge_core::engine;
use rowbridge_core::introspect;
use rowbridge_core::pk_range::{self, LocatePkRangeRequest};
use rowbridge_core::preflight;
use rowbridge_core::schema_diff::{self, DiffOptions, DiffTableSpec};
use rowbridge_core::verify::{self, VerifyTableSpec};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::conn::{conn_ref_schema, resolve_conn, ConnRef};
use crate::protocol::{tool_err, tool_ok, ToolAnnotations, ToolDefinition};
use crate::tasks::{ProgressReporter, SpawnSyncParams, TaskManager};

/// MCP 服务端运行时策略配置。
#[derive(Debug, Clone)]
pub struct ServerPolicy {
    /// 只读模式：禁用所有写入与控制类工具（sync_schema / sync_tables / control_sync_task）
    pub read_only: bool,
    /// 禁止清空目标表（truncate_target: true）
    pub disable_truncate: bool,
    /// 只允许使用 ~/.RowBridge/connections.json 中已保存的数据源
    pub saved_connections_only: bool,
    /// sync_tables 默认同步等待秒数；超时后自动转后台继续跑并返回 task_id
    pub default_wait_seconds: u64,
}

impl Default for ServerPolicy {
    fn default() -> Self {
        Self {
            read_only: false,
            disable_truncate: false,
            saved_connections_only: false,
            default_wait_seconds: 30,
        }
    }
}

/// 服务端使用说明（通过 `initialize.result.instructions` 提供给 Agent）。
pub fn server_instructions(policy: &ServerPolicy) -> String {
    let mut lines = vec![
        "RowBridge MCP Server 提供 MySQL/MariaDB 按单列整型主键分批同步数据与表结构的能力。".to_string(),
        "推荐工作流：".to_string(),
        "1. 调用 list_connections 查看 ~/.RowBridge/connections.json 中已保存的数据源（无需暴露密码）。".to_string(),
        "2. 调用 list_schemas / list_tables / describe_table 确认库、表、索引与单列整型主键兼容性；如需对比源库与目标库的列/索引/触发器结构差异，调用只读工具 diff_schema（支持单表或整库对比，并输出适配目标版本的建议 DDL）。".to_string(),
        "3. 大表按时间或业务条件抽数前，严禁裸传 filter 全表扫主键；必须先调用只读工具 locate_pk_range（内置 EXPLAIN 索引护栏，拦截全表/全索引扫描，优先走 InnoDB 覆盖索引）低成本获取精确的 [min_id, max_id]，再将 start_id/end_id 传给后续预检与同步；仅需最新 N 条无业务过滤时可直接用 latest_rows。".to_string(),
        "4. 执行写入前，务必先调用 preflight_sync 做只读预检，查看兼容性检查项、预计行数与建表/补列 DDL。".to_string(),
        "5. 如只需建库/建表/补列，调用 sync_schema；如需搬运数据，调用 sync_tables（支持 start_id/end_id、latest_rows 快捷抽样最新 N 行、max_rows_per_sec/batch_delay_ms 限速保护生产只读库）。".to_string(),
        "6. 大表同步时，sync_tables 可设 background=true 或 detach=true（脱离当前 Agent 会话在独立子进程持续运行，关闭对话不中断）；随后通过 get_sync_task 查进度、control_sync_task 暂停/继续/取消，也可在 RowBridge.app「进行中」直接实时查看与管控。".to_string(),
        "7. 同步完成后，可调用 verify_sync 比对源/目标表行数、MIN/MAX 主键与抽样行逐列一致性。".to_string(),
        "安全提醒：已开启 readonly=true 的只读数据源在代码层硬拦截写入；写入默认使用幂等 UPSERT（断点续跑使用 cursor_start='resume'）；truncate_target=true 会先 TRUNCATE 目标表，请务必先与用户确认后再开启。".to_string(),
    ];
    if policy.read_only {
        lines.push("当前服务端处于只读模式（--read-only），仅开放查询与预检工具。".to_string());
    }
    if policy.disable_truncate {
        lines.push("当前服务端已禁用 truncate_target（--disable-truncate）。".to_string());
    }
    if policy.saved_connections_only {
        lines.push(
            "当前服务端仅允许引用已保存数据源（--saved-connections-only），不支持临时连接参数。"
                .to_string(),
        );
    }
    lines.join("\n")
}

/// 生成当前策略下对外暴露的工具列表。
pub fn list_tool_definitions(policy: &ServerPolicy) -> Vec<ToolDefinition> {
    let conn_schema = conn_ref_schema("MySQL 数据源连接", policy.saved_connections_only);
    let src_schema = conn_ref_schema("源端 MySQL 数据源连接", policy.saved_connections_only);
    let dst_schema = conn_ref_schema("目标端 MySQL 数据源连接", policy.saved_connections_only);

    let tables_input_schema = json!({
        "type": "array",
        "minItems": 1,
        "description": "要同步的表清单。每项可以是源表名字符串（如 \"orders\"），也可以是逐表覆盖配置对象",
        "items": {
            "oneOf": [
                {
                    "type": "string",
                    "description": "源表名（目标表默认同名，选项跟随全局 options）"
                },
                {
                    "type": "object",
                    "required": ["table"],
                    "properties": {
                        "table": { "type": "string", "description": "源表名" },
                        "dst_table": { "type": "string", "description": "目标表名（可选，默认与源表同名）" },
                        "columns": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "仅同步指定列（可选，默认同步全部可写列）"
                        },
                        "cursor_start": {
                            "type": "string",
                            "enum": ["full", "resume", "custom"],
                            "description": "本表独立游标模式：full(全量) / resume(从目标表 MAX(pk) 续跑) / custom(自定义 start_id)"
                        },
                        "start_id": { "type": "string", "description": "本表自定义起始主键值（闭区间 >=，填了会自动推导 cursor_start=custom）" },
                        "end_id": { "type": "string", "description": "本表结束主键值（闭区间 <=，不填表示同步到最后）" },
                        "filter": { "type": "string", "description": "本表附加 SQL WHERE 过滤条件（不含 WHERE 关键字，如 status = 1 AND deleted_at IS NULL）。注意：大表严禁不带 start_id/end_id 裸传 filter，请先调用 locate_pk_range 走索引定位主键边界" },
                        "truncate_target": { "type": "boolean", "description": "同步前是否 TRUNCATE 目标表（高危，需明确确认）" },
                        "create_table": { "type": "boolean", "description": "目标表不存在时是否自动建表" },
                        "strip_foreign_keys": { "type": "boolean", "description": "自动建表时是否剥离外键约束" },
                        "strip_auto_increment": { "type": "boolean", "description": "自动建表时是否移除 AUTO_INCREMENT= 初始值" },
                        "map_collation": { "type": "boolean", "description": "自动建表时是否做高版本 collation 降级映射" },
                        "compat_57_ddl": { "type": "boolean", "description": "目标为 MySQL 5.7 时是否自动移除 8.0 独有 INVISIBLE/CHECK 语法" },
                        "continue_on_error": { "type": "boolean", "description": "本表出错时是否继续同步其它表" },
                        "table_parallelism": { "type": "integer", "minimum": 1, "maximum": 32, "description": "单表主键分片并行线程数（默认跟随全局）" },
                        "latest_rows": { "type": "integer", "minimum": 1, "description": "快捷抽样：仅同步源表按主键倒序的最新 N 条记录（引擎自动定位起点主键）" }
                    },
                    "additionalProperties": false
                }
            ]
        }
    });

    let options_schema = json!({
        "type": "object",
        "description": "全局任务选项（所有字段均可选，未指定则使用安全默认值）",
        "properties": {
            "parallelism": { "type": "integer", "minimum": 1, "maximum": 32, "default": 2, "description": "多表并发同步数量" },
            "table_parallelism": { "type": "integer", "minimum": 1, "maximum": 32, "default": 1, "description": "单表内部主键分片并行线程数（大表可设 2~8）" },
            "batch_size": { "type": "integer", "minimum": 1, "maximum": 100000, "default": 1000, "description": "初始每批行数" },
            "max_batch_size": { "type": "integer", "minimum": 1, "maximum": 100000, "default": 10000, "description": "自适应批大小上限" },
            "adaptive_batch": { "type": "boolean", "default": true, "description": "是否按吞吐与包大小自适应调整批大小" },
            "cursor_start": { "type": "string", "enum": ["full", "resume", "custom"], "default": "full", "description": "全局游标起点策略" },
            "write_mode": { "type": "string", "enum": ["upsert", "insert_ignore", "insert"], "default": "upsert", "description": "写入冲突策略（默认 upsert 幂等可重跑）" },
            "start_id": { "type": "string", "description": "全局自定义起始主键值（闭区间 >=）" },
            "end_id": { "type": "string", "description": "全局结束主键值（闭区间 <=）" },
            "latest_rows": { "type": "integer", "minimum": 1, "description": "全局快捷抽样：仅同步各表最新 N 条记录" },
            "create_table": { "type": "boolean", "default": true, "description": "目标表不存在时是否自动建表" },
            "create_database": { "type": "boolean", "default": true, "description": "目标库不存在时是否自动建库" },
            "strip_foreign_keys": { "type": "boolean", "default": true, "description": "建表时剥离外键约束" },
            "strip_auto_increment": { "type": "boolean", "default": true, "description": "建表时移除 AUTO_INCREMENT= 选项" },
            "map_collation": { "type": "boolean", "default": true, "description": "建表时降级高版本 collation（如 utf8mb4_0900_ai_ci）" },
            "compat_57_ddl": { "type": "boolean", "default": true, "description": "目标为 MySQL 5.7 时自动移除 INVISIBLE/CHECK 等 8.0 独有建表语法" },
            "add_missing_columns": { "type": "boolean", "default": true, "description": "目标表比源表少列时同步前自动 ALTER TABLE ADD COLUMN" },
            "disable_foreign_key_checks": { "type": "boolean", "default": false, "description": "目标会话级关闭 foreign_key_checks=0" },
            "truncate_target": { "type": "boolean", "default": false, "description": "同步前清空目标表 TRUNCATE TABLE（高危操作）" },
            "relax_sql_mode": { "type": "boolean", "default": false, "description": "目标会话级放宽 sql_mode=''（兼容零日期等历史数据）" },
            "continue_on_error": { "type": "boolean", "default": true, "description": "单表失败时是否继续其它表" },
            "max_retries": { "type": "integer", "minimum": 0, "maximum": 20, "default": 3, "description": "网络抖动/死锁重试次数" },
            "max_rows_per_sec": { "type": "integer", "minimum": 1, "description": "生产保护限速：每张表吞吐上限（行/秒，不填表示不限速）" },
            "batch_delay_ms": { "type": "integer", "minimum": 0, "maximum": 60000, "default": 0, "description": "生产保护限速：每批写入后主动休眠毫秒数" }
        },
        "additionalProperties": false
    });

    let mut tools = vec![
        ToolDefinition {
            name: "list_connections".into(),
            description: "列出 ~/.RowBridge/connections.json 中已保存的 MySQL 数据源清单（已脱敏，不含密码）。后续工具可直接用名称或 ID 引用连接。".into(),
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            annotations: ToolAnnotations {
                title: "列出已保存数据源".into(),
                read_only_hint: true,
                destructive_hint: false,
                idempotent_hint: true,
                open_world_hint: false,
            },
        },
        ToolDefinition {
            name: "test_connection".into(),
            description: "测试指定 MySQL/MariaDB 数据源的连通性，返回数据库版本、是否为 MariaDB、可见库数量及 max_allowed_packet。".into(),
            input_schema: json!({
                "type": "object",
                "required": ["connection"],
                "properties": {
                    "connection": conn_schema.clone()
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations {
                title: "测试数据源连接".into(),
                read_only_hint: true,
                destructive_hint: false,
                idempotent_hint: true,
                open_world_hint: true,
            },
        },
        ToolDefinition {
            name: "list_schemas".into(),
            description: "列出指定 MySQL 数据源上的非系统数据库（schema）及其默认字符集与排序规则。".into(),
            input_schema: json!({
                "type": "object",
                "required": ["connection"],
                "properties": {
                    "connection": conn_schema.clone()
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations {
                title: "列出数据库".into(),
                read_only_hint: true,
                destructive_hint: false,
                idempotent_hint: true,
                open_world_hint: true,
            },
        },
        ToolDefinition {
            name: "list_tables".into(),
            description: "列出指定数据库下的表，附带估算行数、存储引擎、主键以及是否可被 RowBridge 同步（支持关键词过滤与数量限制）。".into(),
            input_schema: json!({
                "type": "object",
                "required": ["connection", "schema"],
                "properties": {
                    "connection": conn_schema.clone(),
                    "schema": { "type": "string", "description": "数据库名" },
                    "search": { "type": "string", "description": "可选：按表名子串过滤（忽略大小写）" },
                    "only_syncable": { "type": "boolean", "default": false, "description": "是否仅返回满足单列主键条件的表" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "default": 200, "description": "最多返回的表数量" }
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations {
                title: "列出数据库表".into(),
                read_only_hint: true,
                destructive_hint: false,
                idempotent_hint: true,
                open_world_hint: true,
            },
        },
        ToolDefinition {
            name: "describe_table".into(),
            description: "查看单张表的完整列定义、主键、索引、触发器、可复制列及 RowBridge 单列整型主键兼容性诊断。".into(),
            input_schema: json!({
                "type": "object",
                "required": ["connection", "schema", "table"],
                "properties": {
                    "connection": conn_schema.clone(),
                    "schema": { "type": "string", "description": "数据库名" },
                    "table": { "type": "string", "description": "表名" }
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations {
                title: "查看表结构详情".into(),
                read_only_hint: true,
                destructive_hint: false,
                idempotent_hint: true,
                open_world_hint: true,
            },
        },
        ToolDefinition {
            name: "locate_pk_range".into(),
            description: "低成本走索引定位单张表的最小/最大主键 ID（只读）：先跑 EXPLAIN 检查执行计划，默认硬拦截全表扫描（type=ALL）、全索引扫描（type=index）及超大扫描，优先利用 InnoDB 二级覆盖索引快速返回 [min_id, max_id] 与可直接复用的 sync_tables 参数模板。大表按业务条件同步前务必先调用本工具定位 start_id/end_id。".into(),
            input_schema: json!({
                "type": "object",
                "required": ["connection", "schema", "table"],
                "properties": {
                    "connection": conn_schema,
                    "schema": { "type": "string", "description": "数据库名" },
                    "table": { "type": "string", "description": "表名" },
                    "filter": {
                        "type": "string",
                        "description": "可选：SQL WHERE 条件表达式（不含 WHERE 关键字，如 created_at >= '2026-11-01 00:00:00' AND created_at < '2026-11-08 00:00:00'）。省略时走纯索引端点查询全表 MIN/MAX 主键；建议条件命中二级索引最左前缀且不对索引列套函数"
                    },
                    "index_hint": {
                        "type": "string",
                        "description": "可选：强制使用的索引名（通过 FORCE INDEX 避免优化器误选全表扫描，需存在于 describe_table 返回的索引列表中）"
                    },
                    "max_explain_rows": {
                        "type": "integer",
                        "minimum": 1,
                        "default": 500000,
                        "description": "EXPLAIN 预估扫描行数安全上限（超过则拦截以保护数据库负载）"
                    },
                    "allow_full_scan": {
                        "type": "boolean",
                        "default": false,
                        "description": "是否放行全表/全索引扫描（默认 false；仅在确认为小表时显式设为 true）"
                    },
                    "dry_run": {
                        "type": "boolean",
                        "default": false,
                        "description": "设为 true 时仅执行 EXPLAIN 与索引安全检查，不查询实际表数据"
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 500,
                        "maximum": 30000,
                        "default": 8000,
                        "description": "单句查询超时毫秒数"
                    }
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations {
                title: "走索引定位主键范围".into(),
                read_only_hint: true,
                destructive_hint: false,
                idempotent_hint: true,
                open_world_hint: true,
            },
        },
        ToolDefinition {
            name: "diff_schema".into(),
            description: "深度对比源库与目标库的表结构差异（只读）：比对缺表/多表、列缺失/多余、列类型与长度收窄、可空性、默认值、Extra、Collation、索引（唯一性与列顺序）及触发器差异，并自动生成适配目标版本的建议建表/补列 DDL。支持单表、多表或整库对比。".into(),
            input_schema: json!({
                "type": "object",
                "required": ["source", "target", "source_schema"],
                "properties": {
                    "source": src_schema.clone(),
                    "target": dst_schema.clone(),
                    "source_schema": { "type": "string", "description": "源数据库名" },
                    "target_schema": { "type": "string", "description": "目标数据库名（可选，默认与 source_schema 同名）" },
                    "tables": {
                        "type": "array",
                        "description": "可选：指定要对比的表清单（表名字符串或 { table, dst_table } 对象）；省略或为空时对比整个源库所有非视图表，并列出目标库多出的表",
                        "items": {
                            "oneOf": [
                                { "type": "string" },
                                {
                                    "type": "object",
                                    "required": ["table"],
                                    "properties": {
                                        "table": { "type": "string" },
                                        "dst_table": { "type": "string" }
                                    },
                                    "additionalProperties": false
                                }
                            ]
                        }
                    },
                    "ignore_collation": {
                        "type": "boolean",
                        "default": false,
                        "description": "是否忽略列级 collation 差异（如 8.0 utf8mb4_0900_ai_ci 与 5.7 utf8mb4_general_ci）"
                    },
                    "include_extra_tables": {
                        "type": "boolean",
                        "default": true,
                        "description": "整库对比时是否列出目标库存在但源库不存在的表"
                    },
                    "include_ddl": {
                        "type": "boolean",
                        "default": true,
                        "description": "对目标缺失的表/列是否同时返回改写后的建议 CREATE TABLE / ALTER TABLE DDL"
                    }
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations {
                title: "对比源与目标表结构差异".into(),
                read_only_hint: true,
                destructive_hint: false,
                idempotent_hint: true,
                open_world_hint: true,
            },
        },
        ToolDefinition {
            name: "preflight_sync".into(),
            description: "对计划同步的一批表执行只读预检：校验源/目标版本、主键合法性、列类型与字符集差异、预计同步行数、是否需建库/建表/补列以及改写后的 DDL，不执行任何写入。".into(),
            input_schema: json!({
                "type": "object",
                "required": ["source", "target", "source_schema", "tables"],
                "properties": {
                    "source": src_schema.clone(),
                    "target": dst_schema.clone(),
                    "source_schema": { "type": "string", "description": "源数据库名" },
                    "target_schema": { "type": "string", "description": "目标数据库名（可选，默认与 source_schema 同名）" },
                    "tables": tables_input_schema.clone(),
                    "options": options_schema.clone()
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations {
                title: "同步前只读预检".into(),
                read_only_hint: true,
                destructive_hint: false,
                idempotent_hint: true,
                open_world_hint: true,
            },
        },
    ];

    if !policy.read_only {
        tools.push(ToolDefinition {
            name: "sync_schema".into(),
            description: "仅同步表结构（纯 DDL，不搬运任何数据行）：自动创建缺失目标库、按改写后的 DDL 自动建表、为目标表补齐源表新增列。".into(),
            input_schema: json!({
                "type": "object",
                "required": ["source", "target", "source_schema", "tables"],
                "properties": {
                    "source": src_schema.clone(),
                    "target": dst_schema.clone(),
                    "source_schema": { "type": "string", "description": "源数据库名" },
                    "target_schema": { "type": "string", "description": "目标数据库名（可选，默认与 source_schema 同名）" },
                    "tables": tables_input_schema.clone(),
                    "options": options_schema.clone()
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations {
                title: "仅同步表结构".into(),
                read_only_hint: false,
                destructive_hint: false,
                idempotent_hint: true,
                open_world_hint: true,
            },
        });

        tools.push(ToolDefinition {
            name: "sync_tables".into(),
            description: "按单列整型主键分批把数据从源库同步到目标库（自动先做预检，存在阻塞错误或目标开启只读保护时拒绝启动）。小表在 wait_seconds 内同步等待；大表可设 background=true 或 detach=true（脱离当前 Agent 会话持续运行，关窗不中断）。".into(),
            input_schema: json!({
                "type": "object",
                "required": ["source", "target", "source_schema", "tables"],
                "properties": {
                    "source": src_schema.clone(),
                    "target": dst_schema.clone(),
                    "source_schema": { "type": "string", "description": "源数据库名" },
                    "target_schema": { "type": "string", "description": "目标数据库名（可选，默认与 source_schema 同名）" },
                    "tables": tables_input_schema.clone(),
                    "options": options_schema,
                    "background": {
                        "type": "boolean",
                        "default": false,
                        "description": "设为 true 时预检通过后立即在后台启动并返回 task_id，适合大表同步"
                    },
                    "detach": {
                        "type": "boolean",
                        "default": false,
                        "description": "设为 true 时在独立脱离进程组的子进程运行（隐含 background=true），关闭 Agent 对话也不会中断大表同步，可在 RowBridge.app 或新会话持续查看与控制"
                    },
                    "wait_seconds": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 300,
                        "default": policy.default_wait_seconds,
                        "description": "非后台模式下的最长同步等待秒数；超时后任务继续在后台运行并返回 task_id 与当前进度"
                    }
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations {
                title: "执行表数据同步".into(),
                read_only_hint: false,
                destructive_hint: true,
                idempotent_hint: false,
                open_world_hint: true,
            },
        });
    }

    tools.push(ToolDefinition {
        name: "verify_sync".into(),
        description: "同步后只读一致性验收：比对源表与目标表的行数、MIN/MAX 主键范围，以及头尾确定性抽样行的逐列数据一致性（绝不使用 ORDER BY RAND 全表扫）。".into(),
        input_schema: json!({
            "type": "object",
            "required": ["source", "target", "source_schema", "tables"],
            "properties": {
                "source": src_schema,
                "target": dst_schema,
                "source_schema": { "type": "string", "description": "源数据库名" },
                "target_schema": { "type": "string", "description": "目标数据库名（可选，默认与 source_schema 同名）" },
                "tables": {
                    "type": "array",
                    "minItems": 1,
                    "description": "要验收的表清单（表名字符串或带区间/过滤的对象）",
                    "items": {
                        "oneOf": [
                            { "type": "string" },
                            {
                                "type": "object",
                                "required": ["table"],
                                "properties": {
                                    "table": { "type": "string" },
                                    "dst_table": { "type": "string" },
                                    "start_id": { "type": "string" },
                                    "end_id": { "type": "string" },
                                    "filter": { "type": "string" }
                                },
                                "additionalProperties": false
                            }
                        ]
                    }
                },
                "sample_size": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 200,
                    "default": 20,
                    "description": "每张表确定性抽样逐列比对的行数（0 表示仅核对行数与 MIN/MAX 主键）"
                }
            },
            "additionalProperties": false
        }),
        annotations: ToolAnnotations {
            title: "同步后只读一致性验收".into(),
            read_only_hint: true,
            destructive_hint: false,
            idempotent_hint: true,
            open_world_hint: true,
        },
    });

    tools.push(ToolDefinition {
        name: "list_sync_tasks".into(),
        description: "列出当前 MCP 会话中的活跃/已完成同步任务，以及 ~/.RowBridge/rowbridge.db 中的历史同步任务摘要。".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 20, "description": "最多返回的任务条数" }
            },
            "additionalProperties": false
        }),
        annotations: ToolAnnotations {
            title: "列出同步任务".into(),
            read_only_hint: true,
            destructive_hint: false,
            idempotent_hint: true,
            open_world_hint: false,
        },
    });

    tools.push(ToolDefinition {
        name: "get_sync_task".into(),
        description: "查询指定同步任务的实时状态、逐表行数/游标/速率/分片进度、最终报告与日志（支持查询后台运行中的任务以及 SQLite 历史任务）。".into(),
        input_schema: json!({
            "type": "object",
            "required": ["task_id"],
            "properties": {
                "task_id": { "type": "string", "description": "任务 ID（由 sync_tables 或 list_sync_tasks 返回）" },
                "include_logs": { "type": "boolean", "default": true, "description": "是否附带任务日志" },
                "log_limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 100, "description": "最多返回的日志条数" }
            },
            "additionalProperties": false
        }),
        annotations: ToolAnnotations {
            title: "查询同步任务详情".into(),
            read_only_hint: true,
            destructive_hint: false,
            idempotent_hint: true,
            open_world_hint: false,
        },
    });

    if !policy.read_only {
        tools.push(ToolDefinition {
            name: "control_sync_task".into(),
            description: "控制当前 MCP 会话中运行/暂停中的同步任务：pause（暂停）、resume（继续）或 cancel（优雅取消，已写入进度保留并可续跑）。".into(),
            input_schema: json!({
                "type": "object",
                "required": ["task_id", "action"],
                "properties": {
                    "task_id": { "type": "string", "description": "正在运行或已暂停的任务 ID" },
                    "action": { "type": "string", "enum": ["pause", "resume", "cancel"], "description": "控制动作" }
                },
                "additionalProperties": false
            }),
            annotations: ToolAnnotations {
                title: "控制同步任务".into(),
                read_only_hint: false,
                destructive_hint: false,
                idempotent_hint: false,
                open_world_hint: false,
            },
        });
    }

    tools
}

/// 检查工具名称是否存在于已知工具全集里。
pub fn is_known_tool(name: &str) -> bool {
    matches!(
        name,
        "list_connections"
            | "test_connection"
            | "list_schemas"
            | "list_tables"
            | "describe_table"
            | "locate_pk_range"
            | "diff_schema"
            | "preflight_sync"
            | "sync_schema"
            | "sync_tables"
            | "verify_sync"
            | "list_sync_tasks"
            | "get_sync_task"
            | "control_sync_task"
    )
}

/// 分发执行工具调用。返回符合 MCP `tools/call` 结构的 JSON Value。
pub async fn execute_tool(
    name: &str,
    arguments: Value,
    policy: &ServerPolicy,
    tasks: Arc<TaskManager>,
    progress: Option<ProgressReporter>,
    request_cancel: CancellationToken,
) -> Value {
    match name {
        "list_connections" => handle_list_connections(),
        "test_connection" => handle_test_connection(arguments, policy).await,
        "list_schemas" => handle_list_schemas(arguments, policy).await,
        "list_tables" => handle_list_tables(arguments, policy).await,
        "describe_table" => handle_describe_table(arguments, policy).await,
        "locate_pk_range" => handle_locate_pk_range(arguments, policy).await,
        "diff_schema" => handle_diff_schema(arguments, policy).await,
        "preflight_sync" => handle_preflight_sync(arguments, policy).await,
        "sync_schema" => {
            if policy.read_only {
                return tool_err("当前 MCP 服务端运行在 --read-only 只读模式，禁止执行 sync_schema", None);
            }
            handle_sync_schema(arguments, policy).await
        }
        "sync_tables" => {
            if policy.read_only {
                return tool_err("当前 MCP 服务端运行在 --read-only 只读模式，禁止执行 sync_tables", None);
            }
            handle_sync_tables(arguments, policy, tasks, progress, request_cancel).await
        }
        "verify_sync" => handle_verify_sync(arguments, policy).await,
        "list_sync_tasks" => handle_list_sync_tasks(arguments, tasks),
        "get_sync_task" => handle_get_sync_task(arguments, tasks),
        "control_sync_task" => {
            if policy.read_only {
                return tool_err("当前 MCP 服务端运行在 --read-only 只读模式，禁止执行 control_sync_task", None);
            }
            handle_control_sync_task(arguments, tasks)
        }
        other => tool_err(format!("未知工具: {other}"), None),
    }
}

// ============================================================================
// 参数模型
// ============================================================================

#[derive(Debug, Deserialize)]
struct SingleConnArgs {
    connection: ConnRef,
}

#[derive(Debug, Deserialize)]
struct ListTablesArgs {
    connection: ConnRef,
    schema: String,
    #[serde(default)]
    search: Option<String>,
    #[serde(default)]
    only_syncable: bool,
    #[serde(default = "default_table_limit")]
    limit: usize,
}

fn default_table_limit() -> usize {
    200
}

#[derive(Debug, Deserialize)]
struct DescribeTableArgs {
    connection: ConnRef,
    schema: String,
    table: String,
}

#[derive(Debug, Deserialize)]
struct LocatePkRangeArgs {
    connection: ConnRef,
    schema: String,
    table: String,
    #[serde(default)]
    filter: Option<String>,
    #[serde(default)]
    index_hint: Option<String>,
    #[serde(default)]
    max_explain_rows: Option<u64>,
    #[serde(default)]
    allow_full_scan: bool,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum TableInput {
    Name(String),
    Spec(TableSpecInput),
}

#[derive(Debug, Clone, Deserialize)]
pub struct TableSpecInput {
    pub table: String,
    #[serde(default)]
    pub dst_table: Option<String>,
    #[serde(default)]
    pub columns: Vec<String>,
    #[serde(default)]
    pub cursor_start: Option<CursorStart>,
    #[serde(default)]
    pub start_id: Option<String>,
    #[serde(default)]
    pub end_id: Option<String>,
    #[serde(default)]
    pub filter: Option<String>,
    #[serde(default)]
    pub truncate_target: Option<bool>,
    #[serde(default)]
    pub create_table: Option<bool>,
    #[serde(default)]
    pub strip_foreign_keys: Option<bool>,
    #[serde(default)]
    pub strip_auto_increment: Option<bool>,
    #[serde(default)]
    pub map_collation: Option<bool>,
    #[serde(default)]
    pub compat_57_ddl: Option<bool>,
    #[serde(default)]
    pub continue_on_error: Option<bool>,
    #[serde(default)]
    pub table_parallelism: Option<usize>,
    #[serde(default)]
    pub latest_rows: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct OptionsInput {
    #[serde(default)]
    pub parallelism: Option<usize>,
    #[serde(default)]
    pub table_parallelism: Option<usize>,
    #[serde(default)]
    pub batch_size: Option<usize>,
    #[serde(default)]
    pub max_batch_size: Option<usize>,
    #[serde(default)]
    pub adaptive_batch: Option<bool>,
    #[serde(default)]
    pub cursor_start: Option<CursorStart>,
    #[serde(default)]
    pub write_mode: Option<WriteMode>,
    #[serde(default)]
    pub start_id: Option<String>,
    #[serde(default)]
    pub end_id: Option<String>,
    #[serde(default)]
    pub latest_rows: Option<u64>,
    #[serde(default)]
    pub create_table: Option<bool>,
    #[serde(default)]
    pub create_database: Option<bool>,
    #[serde(default)]
    pub strip_foreign_keys: Option<bool>,
    #[serde(default)]
    pub strip_auto_increment: Option<bool>,
    #[serde(default)]
    pub map_collation: Option<bool>,
    #[serde(default)]
    pub compat_57_ddl: Option<bool>,
    #[serde(default)]
    pub add_missing_columns: Option<bool>,
    #[serde(default)]
    pub disable_foreign_key_checks: Option<bool>,
    #[serde(default)]
    pub truncate_target: Option<bool>,
    #[serde(default)]
    pub relax_sql_mode: Option<bool>,
    #[serde(default)]
    pub continue_on_error: Option<bool>,
    #[serde(default)]
    pub max_retries: Option<u32>,
    #[serde(default)]
    pub max_rows_per_sec: Option<u64>,
    #[serde(default)]
    pub batch_delay_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct SyncCommonArgs {
    source: ConnRef,
    target: ConnRef,
    source_schema: String,
    #[serde(default)]
    target_schema: Option<String>,
    tables: Vec<TableInput>,
    #[serde(default)]
    options: OptionsInput,
}

#[derive(Debug, Deserialize)]
struct SyncTablesArgs {
    #[serde(flatten)]
    common: SyncCommonArgs,
    #[serde(default)]
    background: bool,
    #[serde(default)]
    detach: bool,
    #[serde(default)]
    wait_seconds: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum VerifyTableInput {
    Name(String),
    Spec {
        table: String,
        #[serde(default)]
        dst_table: Option<String>,
        #[serde(default)]
        start_id: Option<String>,
        #[serde(default)]
        end_id: Option<String>,
        #[serde(default)]
        filter: Option<String>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum DiffTableInput {
    Name(String),
    Spec {
        table: String,
        #[serde(default)]
        dst_table: Option<String>,
    },
}

#[derive(Debug, Deserialize)]
struct DiffSchemaArgs {
    source: ConnRef,
    target: ConnRef,
    source_schema: String,
    #[serde(default)]
    target_schema: Option<String>,
    #[serde(default)]
    tables: Vec<DiffTableInput>,
    #[serde(default)]
    ignore_collation: bool,
    #[serde(default = "default_true")]
    include_extra_tables: bool,
    #[serde(default = "default_true")]
    include_ddl: bool,
}

#[derive(Debug, Deserialize)]
struct VerifySyncArgs {
    source: ConnRef,
    target: ConnRef,
    source_schema: String,
    #[serde(default)]
    target_schema: Option<String>,
    tables: Vec<VerifyTableInput>,
    #[serde(default = "default_sample_size")]
    sample_size: usize,
}

fn default_sample_size() -> usize {
    20
}

#[derive(Debug, Deserialize)]
struct ListSyncTasksArgs {
    #[serde(default = "default_task_limit")]
    limit: usize,
}

fn default_task_limit() -> usize {
    20
}

#[derive(Debug, Deserialize)]
struct GetSyncTaskArgs {
    task_id: String,
    #[serde(default = "default_true")]
    include_logs: bool,
    #[serde(default = "default_log_limit")]
    log_limit: usize,
}

fn default_true() -> bool {
    true
}

fn default_log_limit() -> usize {
    100
}

#[derive(Debug, Deserialize)]
struct ControlSyncTaskArgs {
    task_id: String,
    action: String,
}

// ============================================================================
// 参数构建与校验（纯函数，方便单元测试）
// ============================================================================

fn normalize_opt_string(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

pub fn build_task_options(input: &OptionsInput) -> Result<TaskOptions, String> {
    let mut opts = TaskOptions::default();

    if let Some(p) = input.parallelism {
        if !(1..=32).contains(&p) {
            return Err(format!("options.parallelism 必须在 1..=32 之间（当前: {p}）"));
        }
        opts.parallelism = p;
    }
    if let Some(tp) = input.table_parallelism {
        if !(1..=32).contains(&tp) {
            return Err(format!(
                "options.table_parallelism 必须在 1..=32 之间（当前: {tp}）"
            ));
        }
        opts.table_parallelism = tp;
    }
    if let Some(b) = input.batch_size {
        if !(1..=100_000).contains(&b) {
            return Err(format!("options.batch_size 必须在 1..=100000 之间（当前: {b}）"));
        }
        opts.batch_size = b;
    }
    if let Some(mb) = input.max_batch_size {
        if !(1..=100_000).contains(&mb) {
            return Err(format!(
                "options.max_batch_size 必须在 1..=100000 之间（当前: {mb}）"
            ));
        }
        opts.max_batch_size = mb;
    }
    if opts.max_batch_size < opts.batch_size {
        opts.max_batch_size = opts.batch_size;
    }
    if let Some(v) = input.adaptive_batch {
        opts.adaptive_batch = v;
    }

    let start_id = normalize_opt_string(input.start_id.clone());
    let end_id = normalize_opt_string(input.end_id.clone());

    opts.cursor_start = match (input.cursor_start, &start_id) {
        (Some(CursorStart::Full), Some(_)) => {
            return Err(
                "options.cursor_start='full' 与 options.start_id 冲突：指定 start_id 请使用 cursor_start='custom' 或省略 cursor_start".to_string(),
            );
        }
        (Some(CursorStart::Resume), Some(_)) => {
            return Err(
                "options.cursor_start='resume' 与 options.start_id 冲突：断点续跑自动从目标表 MAX(pk) 继续，无需提供 start_id".to_string(),
            );
        }
        (Some(cs), _) => cs,
        (None, Some(_)) => CursorStart::Custom,
        (None, None) => CursorStart::Full,
    };
    opts.start_id = start_id;
    opts.end_id = end_id;

    if let Some(v) = input.write_mode {
        opts.write_mode = v;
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
        if v > 20 {
            return Err(format!("options.max_retries 不能超过 20（当前: {v}）"));
        }
        opts.max_retries = v;
    }
    if let Some(n) = input.latest_rows {
        if n == 0 {
            return Err("options.latest_rows 必须大于 0".to_string());
        }
        opts.latest_rows = Some(n);
    }
    if let Some(rps) = input.max_rows_per_sec {
        if rps == 0 {
            return Err("options.max_rows_per_sec 必须大于 0".to_string());
        }
        opts.max_rows_per_sec = Some(rps);
    }
    if let Some(delay) = input.batch_delay_ms {
        if delay > 60_000 {
            return Err(format!("options.batch_delay_ms 不能超过 60000（当前: {delay}）"));
        }
        opts.batch_delay_ms = delay;
    }

    Ok(opts)
}

pub fn build_table_tasks(
    source_schema: &str,
    target_schema: &str,
    inputs: &[TableInput],
) -> Result<Vec<TableTaskConfig>, String> {
    let src_schema = source_schema.trim();
    let dst_schema = target_schema.trim();
    if src_schema.is_empty() {
        return Err("source_schema 不能为空".to_string());
    }
    if dst_schema.is_empty() {
        return Err("target_schema 不能为空".to_string());
    }
    if inputs.is_empty() {
        return Err("tables 不能为空，请至少指定一张要同步的表".to_string());
    }

    let mut out = Vec::with_capacity(inputs.len());
    let mut seen_targets = HashSet::new();

    for (idx, item) in inputs.iter().enumerate() {
        let task = match item {
            TableInput::Name(name) => {
                let t = name.trim();
                if t.is_empty() {
                    return Err(format!("tables[{idx}] 表名不能为空"));
                }
                TableTaskConfig {
                    table: t.to_string(),
                    src_schema: src_schema.to_string(),
                    dst_schema: dst_schema.to_string(),
                    ..Default::default()
                }
            }
            TableInput::Spec(spec) => {
                let t = spec.table.trim();
                if t.is_empty() {
                    return Err(format!("tables[{idx}].table 不能为空"));
                }
                if let Some(tp) = spec.table_parallelism {
                    if !(1..=32).contains(&tp) {
                        return Err(format!(
                            "tables[{idx}].table_parallelism 必须在 1..=32 之间（当前: {tp}）"
                        ));
                    }
                }
                let start_id = normalize_opt_string(spec.start_id.clone());
                let end_id = normalize_opt_string(spec.end_id.clone());
                let cursor_start = match (spec.cursor_start, &start_id) {
                    (Some(CursorStart::Full), Some(_)) => {
                        return Err(format!(
                            "表 '{t}' 的 cursor_start='full' 与 start_id 冲突，请使用 cursor_start='custom' 或省略 cursor_start"
                        ));
                    }
                    (Some(CursorStart::Resume), Some(_)) => {
                        return Err(format!(
                            "表 '{t}' 的 cursor_start='resume' 与 start_id 冲突"
                        ));
                    }
                    (Some(cs), _) => Some(cs),
                    (None, Some(_)) => Some(CursorStart::Custom),
                    (None, None) => None,
                };
                TableTaskConfig {
                    table: t.to_string(),
                    src_schema: src_schema.to_string(),
                    dst_schema: dst_schema.to_string(),
                    dst_table: normalize_opt_string(spec.dst_table.clone()),
                    columns: spec
                        .columns
                        .iter()
                        .map(|c| c.trim().to_string())
                        .filter(|c| !c.is_empty())
                        .collect(),
                    cursor_start,
                    start_id,
                    end_id,
                    truncate_target: spec.truncate_target,
                    create_table: spec.create_table,
                    strip_foreign_keys: spec.strip_foreign_keys,
                    strip_auto_increment: spec.strip_auto_increment,
                    map_collation: spec.map_collation,
                    compat_57_ddl: spec.compat_57_ddl,
                    continue_on_error: spec.continue_on_error,
                    filter: normalize_opt_string(spec.filter.clone()),
                    table_parallelism: spec.table_parallelism,
                    latest_rows: spec.latest_rows.filter(|&n| n > 0),
                }
            }
        };

        let target_key = format!(
            "{}.{}",
            task.dst_schema.to_ascii_lowercase(),
            task.dst_table_name().to_ascii_lowercase()
        );
        if !seen_targets.insert(target_key) {
            return Err(format!(
                "目标表 {}.{} 在 tables 列表中重复出现",
                task.dst_schema,
                task.dst_table_name()
            ));
        }

        out.push(task);
    }

    Ok(out)
}

fn check_truncate_policy(
    policy: &ServerPolicy,
    tasks: &[TableTaskConfig],
    options: &TaskOptions,
) -> Result<(), String> {
    if !policy.disable_truncate {
        return Ok(());
    }
    if options.truncate_target || tasks.iter().any(|t| t.effective_truncate_target(options)) {
        return Err(
            "当前 MCP 服务端已启用 --disable-truncate，禁止执行 TRUNCATE 目标表操作".to_string(),
        );
    }
    Ok(())
}

async fn connect_mysql(cfg: &ConnConfig, role: &str) -> Result<mysql_async::Conn, String> {
    let opts = cfg
        .to_url()
        .map_err(|e| format!("{role}连接配置无效: {e}"))?;
    mysql_async::Conn::new(opts)
        .await
        .map_err(|e| format!("{role}连接失败: {e}"))
}

// ============================================================================
// 各工具具体实现
// ============================================================================

fn handle_list_connections() -> Value {
    let conns = match connections::list() {
        Ok(c) => c,
        Err(e) => return tool_err(format!("读取数据源配置失败: {e}"), None),
    };
    let config_path = connections::config_dir()
        .map(|d| d.join("connections.json").display().to_string())
        .unwrap_or_else(|_| "~/.RowBridge/connections.json".to_string());
    let summaries: Vec<Value> = conns.iter().map(|c| c.safe_summary()).collect();
    tool_ok(json!({
        "count": summaries.len(),
        "config_path": config_path,
        "connections": summaries
    }))
}

async fn handle_test_connection(arguments: Value, policy: &ServerPolicy) -> Value {
    let args: SingleConnArgs = match serde_json::from_value(arguments) {
        Ok(a) => a,
        Err(e) => return tool_err(format!("参数错误: {e}"), None),
    };
    let resolved = match resolve_conn(&args.connection, policy.saved_connections_only) {
        Ok(c) => c,
        Err(e) => return tool_err(e, None),
    };

    let mut conn = match connect_mysql(&resolved.config, "数据源").await {
        Ok(c) => c,
        Err(e) => return tool_err(e, None),
    };
    let version = match introspect::server_version(&mut conn).await {
        Ok(v) => format!("{}.{}.{}", v.0, v.1, v.2),
        Err(e) => {
            let _ = conn.disconnect().await;
            return tool_err(format!("读取数据库版本失败: {e}"), None);
        }
    };
    let is_mariadb = introspect::is_mariadb(&mut conn).await.unwrap_or(false);
    let max_allowed_packet = introspect::max_allowed_packet(&mut conn).await.ok();
    let schema_count = introspect::list_schemas(&mut conn)
        .await
        .map(|s| s.len())
        .unwrap_or(0);
    let _ = conn.disconnect().await;

    tool_ok(json!({
        "ok": true,
        "connection": resolved.label,
        "server_version": version,
        "is_mariadb": is_mariadb,
        "schema_count": schema_count,
        "max_allowed_packet": max_allowed_packet
    }))
}

async fn handle_list_schemas(arguments: Value, policy: &ServerPolicy) -> Value {
    let args: SingleConnArgs = match serde_json::from_value(arguments) {
        Ok(a) => a,
        Err(e) => return tool_err(format!("参数错误: {e}"), None),
    };
    let resolved = match resolve_conn(&args.connection, policy.saved_connections_only) {
        Ok(c) => c,
        Err(e) => return tool_err(e, None),
    };
    let mut conn = match connect_mysql(&resolved.config, "数据源").await {
        Ok(c) => c,
        Err(e) => return tool_err(e, None),
    };
    let schemas = match introspect::list_schemas(&mut conn).await {
        Ok(s) => s,
        Err(e) => {
            let _ = conn.disconnect().await;
            return tool_err(format!("查询数据库列表失败: {e}"), None);
        }
    };
    let _ = conn.disconnect().await;

    tool_ok(json!({
        "connection": resolved.label,
        "count": schemas.len(),
        "schemas": schemas
    }))
}

async fn handle_list_tables(arguments: Value, policy: &ServerPolicy) -> Value {
    let args: ListTablesArgs = match serde_json::from_value(arguments) {
        Ok(a) => a,
        Err(e) => return tool_err(format!("参数错误: {e}"), None),
    };
    let schema = args.schema.trim();
    if schema.is_empty() {
        return tool_err("schema 不能为空", None);
    }
    let resolved = match resolve_conn(&args.connection, policy.saved_connections_only) {
        Ok(c) => c,
        Err(e) => return tool_err(e, None),
    };

    let mut conn = match connect_mysql(&resolved.config, "数据源").await {
        Ok(c) => c,
        Err(e) => return tool_err(e, None),
    };
    let tables = match introspect::list_tables(&mut conn, schema).await {
        Ok(t) => t,
        Err(e) => {
            let _ = conn.disconnect().await;
            return tool_err(format!("查询表列表失败: {e}"), None);
        }
    };
    let pk_rows = introspect::list_primary_keys(&mut conn, schema)
        .await
        .unwrap_or_default();
    let _ = conn.disconnect().await;

    let mut pk_map: HashMap<String, Vec<String>> = HashMap::new();
    for (t, col, _seq, _non_unique) in pk_rows {
        pk_map.entry(t).or_default().push(col);
    }

    let search = args
        .search
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let limit = args.limit.clamp(1, 1000);

    let mut filtered = Vec::new();
    for t in tables {
        if let Some(q) = &search {
            if !t.name.to_ascii_lowercase().contains(q) {
                continue;
            }
        }
        let is_view = t
            .table_type
            .as_deref()
            .map(|ty| ty.eq_ignore_ascii_case("VIEW"))
            .unwrap_or(false);
        let pk_cols = pk_map.get(&t.name);
        let (primary_key, syncable, unsupported_reason) = if is_view {
            (None, false, Some("视图不可同步".to_string()))
        } else {
            match pk_cols {
                Some(cols) if cols.len() == 1 => (Some(cols[0].clone()), true, None),
                Some(cols) if cols.len() > 1 => (
                    Some(cols.join(", ")),
                    false,
                    Some(format!("复合主键 ({})", cols.join(", "))),
                ),
                _ => (None, false, Some("无主键".to_string())),
            }
        };
        if args.only_syncable && !syncable {
            continue;
        }
        filtered.push(json!({
            "name": t.name,
            "rows_estimate": t.rows_estimate.unwrap_or(0),
            "engine": t.engine,
            "primary_key": primary_key,
            "is_view": is_view,
            "syncable": syncable,
            "unsupported_reason": unsupported_reason
        }));
    }

    let total = filtered.len();
    let truncated = total > limit;
    filtered.truncate(limit);

    tool_ok(json!({
        "connection": resolved.label,
        "schema": schema,
        "total": total,
        "returned": filtered.len(),
        "truncated": truncated,
        "tables": filtered
    }))
}

async fn handle_describe_table(arguments: Value, policy: &ServerPolicy) -> Value {
    let args: DescribeTableArgs = match serde_json::from_value(arguments) {
        Ok(a) => a,
        Err(e) => return tool_err(format!("参数错误: {e}"), None),
    };
    let schema = args.schema.trim();
    let table = args.table.trim();
    if schema.is_empty() || table.is_empty() {
        return tool_err("schema 和 table 均不能为空", None);
    }
    let resolved = match resolve_conn(&args.connection, policy.saved_connections_only) {
        Ok(c) => c,
        Err(e) => return tool_err(e, None),
    };

    let mut conn = match connect_mysql(&resolved.config, "数据源").await {
        Ok(c) => c,
        Err(e) => return tool_err(e, None),
    };
    let detail = match introspect::table_detail(&mut conn, schema, table).await {
        Ok(d) => d,
        Err(e) => {
            let _ = conn.disconnect().await;
            return tool_err(format!("读取表结构失败: {e}"), None);
        }
    };
    let rows_estimate = introspect::estimate_rows(&mut conn, schema, table)
        .await
        .unwrap_or(0);
    let _ = conn.disconnect().await;

    let (syncable, pk_column, pk_unsigned, unsupported_reason) = match detail.pk_column() {
        Ok(col) => (true, Some(col.name.clone()), detail.is_unsigned_pk(), None),
        Err(e) => (false, None, false, Some(e.to_string())),
    };
    let copyable_columns: Vec<&str> = detail
        .copyable_columns()
        .into_iter()
        .map(|c| c.name.as_str())
        .collect();

    tool_ok(json!({
        "connection": resolved.label,
        "rows_estimate": rows_estimate,
        "syncable": syncable,
        "pk_column": pk_column,
        "pk_unsigned": pk_unsigned,
        "unsupported_reason": unsupported_reason,
        "copyable_columns": copyable_columns,
        "detail": detail
    }))
}

async fn handle_locate_pk_range(arguments: Value, policy: &ServerPolicy) -> Value {
    let args: LocatePkRangeArgs = match serde_json::from_value(arguments) {
        Ok(a) => a,
        Err(e) => return tool_err(format!("参数错误: {e}"), None),
    };
    let schema = args.schema.trim();
    let table = args.table.trim();
    if schema.is_empty() || table.is_empty() {
        return tool_err("schema 和 table 均不能为空", None);
    }
    if let Some(f) = args.filter.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if let Err(msg) = pk_range::validate_filter_expr(f) {
            return tool_err(format!("filter 校验未通过: {msg}"), None);
        }
    }
    let resolved = match resolve_conn(&args.connection, policy.saved_connections_only) {
        Ok(c) => c,
        Err(e) => return tool_err(e, None),
    };

    let mut conn = match connect_mysql(&resolved.config, "数据源").await {
        Ok(c) => c,
        Err(e) => return tool_err(e, None),
    };
    let req = LocatePkRangeRequest {
        schema: schema.to_string(),
        table: table.to_string(),
        filter: args.filter,
        index_hint: args.index_hint,
        max_explain_rows: args.max_explain_rows,
        allow_full_scan: args.allow_full_scan,
        dry_run: args.dry_run,
        timeout_ms: args.timeout_ms,
    };
    let report = match pk_range::locate_pk_range(&mut conn, &req).await {
        Ok(r) => r,
        Err(e) => {
            let _ = conn.disconnect().await;
            return tool_err(format!("定位主键范围失败: {e}"), None);
        }
    };
    let _ = conn.disconnect().await;

    let payload = json!({
        "connection": resolved.label,
        "report": report
    });
    if report.blocked {
        let msg = report
            .block_reason
            .clone()
            .unwrap_or_else(|| "EXPLAIN 索引安全检查未通过，已拦截执行".into());
        return tool_err(msg, Some(payload));
    }
    tool_ok(payload)
}

struct PreparedSync {
    source_id: Option<String>,
    target_id: Option<String>,
    source_name: String,
    target_name: String,
    source_label: String,
    target_label: String,
    source_endpoint: String,
    target_endpoint: String,
    target_readonly: bool,
    source_schema: String,
    target_schema: String,
    cfg: TaskConfig,
    report: preflight::PreflightReport,
}

async fn prepare_sync(
    args: &SyncCommonArgs,
    policy: &ServerPolicy,
    require_writable_target: bool,
) -> Result<PreparedSync, String> {
    let src = resolve_conn(&args.source, policy.saved_connections_only)?;
    let dst = resolve_conn(&args.target, policy.saved_connections_only)?;

    if require_writable_target && dst.readonly {
        return Err(format!(
            "目标数据源 '{}' 已启用只读保护 (readonly=true)，硬拦截禁止任何写入操作！",
            dst.label
        ));
    }

    let source_schema = args.source_schema.trim().to_string();
    let target_schema = args
        .target_schema
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&source_schema)
        .to_string();

    let options = build_task_options(&args.options)?;
    let tasks = build_table_tasks(&source_schema, &target_schema, &args.tables)?;

    let mut sc = connect_mysql(&src.config, "源库").await?;
    let mut dc = connect_mysql(&dst.config, "目标库").await?;
    let same = preflight::same_instance(&src.config, &dst.config);
    let report = preflight::run(&mut sc, &mut dc, &tasks, &options, same)
        .await
        .map_err(|e| format!("预检失败: {e}"));
    let _ = sc.disconnect().await;
    let _ = dc.disconnect().await;
    let report = report?;

    let cfg = TaskConfig {
        source: src.config,
        target: dst.config,
        tables: tasks,
        options,
    };

    Ok(PreparedSync {
        source_id: src.saved_id,
        target_id: dst.saved_id,
        source_name: src.display_name,
        target_name: dst.display_name,
        source_label: src.label,
        target_label: dst.label,
        source_endpoint: src.endpoint,
        target_endpoint: dst.endpoint,
        target_readonly: dst.readonly,
        source_schema,
        target_schema,
        cfg,
        report,
    })
}

async fn handle_preflight_sync(arguments: Value, policy: &ServerPolicy) -> Value {
    let args: SyncCommonArgs = match serde_json::from_value(arguments) {
        Ok(a) => a,
        Err(e) => return tool_err(format!("参数错误: {e}"), None),
    };
    let prepared = match prepare_sync(&args, policy, false).await {
        Ok(p) => p,
        Err(e) => return tool_err(e, None),
    };
    let any_blocking = prepared.report.any_blocking_error() || prepared.target_readonly;
    let has_schema_changes = prepared.report.has_schema_changes();

    tool_ok(json!({
        "source": prepared.source_label,
        "target": prepared.target_label,
        "target_readonly": prepared.target_readonly,
        "source_schema": prepared.source_schema,
        "target_schema": prepared.target_schema,
        "can_sync": !any_blocking,
        "any_blocking_error": any_blocking,
        "has_schema_changes": has_schema_changes,
        "report": prepared.report
    }))
}

async fn handle_sync_schema(arguments: Value, policy: &ServerPolicy) -> Value {
    let args: SyncCommonArgs = match serde_json::from_value(arguments) {
        Ok(a) => a,
        Err(e) => return tool_err(format!("参数错误: {e}"), None),
    };
    let prepared = match prepare_sync(&args, policy, true).await {
        Ok(p) => p,
        Err(e) => return tool_err(e, None),
    };

    // 表结构同步允许没有整型主键的表，但禁止同物理表同步或目标库缺失且禁用自动建库
    let fatal_schema_errors: Vec<String> = prepared
        .report
        .tables
        .iter()
        .flat_map(|t| t.checks.iter())
        .filter(|c| {
            c.severity == preflight::Severity::Error
                && matches!(
                    c.code.as_str(),
                    "same_source_target_table" | "target_schema_missing"
                )
        })
        .map(|c| c.message.clone())
        .collect();
    if !fatal_schema_errors.is_empty() {
        return tool_err(
            format!("表结构同步被预检拦截: {}", fatal_schema_errors.join("；")),
            Some(json!({ "preflight": prepared.report })),
        );
    }

    match engine::sync_schema(&prepared.cfg, &prepared.report).await {
        Ok(report) => tool_ok(json!({
            "source": prepared.source_label,
            "target": prepared.target_label,
            "source_schema": prepared.source_schema,
            "target_schema": prepared.target_schema,
            "report": report
        })),
        Err(e) => tool_err(format!("表结构同步失败: {e}"), None),
    }
}

async fn handle_sync_tables(
    arguments: Value,
    policy: &ServerPolicy,
    tasks: Arc<TaskManager>,
    progress: Option<ProgressReporter>,
    request_cancel: CancellationToken,
) -> Value {
    let args: SyncTablesArgs = match serde_json::from_value(arguments) {
        Ok(a) => a,
        Err(e) => return tool_err(format!("参数错误: {e}"), None),
    };

    // 提前校验 truncate 策略（在连数据库之前先拦截）
    let opts_preview = match build_task_options(&args.common.options) {
        Ok(o) => o,
        Err(e) => return tool_err(e, None),
    };
    let target_schema_preview = args
        .common
        .target_schema
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(args.common.source_schema.trim());
    let tables_preview = match build_table_tasks(
        &args.common.source_schema,
        target_schema_preview,
        &args.common.tables,
    ) {
        Ok(t) => t,
        Err(e) => return tool_err(e, None),
    };
    if let Err(e) = check_truncate_policy(policy, &tables_preview, &opts_preview) {
        return tool_err(e, None);
    }

    let prepared = match prepare_sync(&args.common, policy, true).await {
        Ok(p) => p,
        Err(e) => return tool_err(e, None),
    };

    if prepared.report.any_blocking_error() {
        return tool_err(
            "预检存在阻塞错误，已拒绝启动数据同步。请检查 details.preflight 中的 error 项并修正参数或表结构。",
            Some(json!({ "preflight": prepared.report })),
        );
    }

    let wait_seconds = if args.background || args.detach {
        0
    } else {
        args.wait_seconds
            .unwrap_or(policy.default_wait_seconds)
            .min(300)
    };

    let task_progress = if wait_seconds > 0 { progress } else { None };
    let spawn_params = SpawnSyncParams {
        cfg: prepared.cfg,
        report: prepared.report,
        source_id: prepared.source_id,
        target_id: prepared.target_id,
        source_name: prepared.source_name,
        target_name: prepared.target_name,
        source_label: prepared.source_label,
        target_label: prepared.target_label,
        source_endpoint: prepared.source_endpoint,
        target_endpoint: prepared.target_endpoint,
        source_schema: prepared.source_schema,
        target_schema: prepared.target_schema,
        progress: task_progress,
    };

    if args.detach {
        match tasks.spawn_detached_sync(spawn_params) {
            Ok((task_id, pid)) => {
                let snap = tasks.get_task(&task_id, true, 20).ok();
                return tool_ok(json!({
                    "task_id": task_id,
                    "status": "running",
                    "background": true,
                    "detached": true,
                    "pid": pid,
                    "message": format!(
                        "同步任务已在独立后台进程 (PID {pid}) 启动，关闭当前 Agent 会话也不会中断；可通过 get_sync_task / control_sync_task 或 RowBridge.app「进行中」持续跟踪与控制。"
                    ),
                    "task": snap
                }));
            }
            Err(e) => return tool_err(e, None),
        }
    }

    let managed = tasks.spawn_sync(spawn_params);

    if wait_seconds == 0 {
        let snap = managed.snapshot(true, 20);
        return tool_ok(json!({
            "task_id": snap.task_id,
            "status": snap.status,
            "background": true,
            "detached": false,
            "message": "同步任务已在后台启动，请调用 get_sync_task 查询实时进度，或调用 control_sync_task 暂停/继续/取消。",
            "task": snap
        }));
    }

    tokio::select! {
        _ = managed.wait_until_done() => {
            let snap = managed.snapshot(true, 100);
            let failed = snap.status == "failed" || snap.report.as_ref().is_some_and(|r| r.failed > 0);
            if failed {
                tool_err(
                    snap.error.clone().unwrap_or_else(|| "同步任务存在失败表".to_string()),
                    Some(json!({ "task": snap })),
                )
            } else {
                tool_ok(json!({
                    "task_id": snap.task_id,
                    "status": snap.status,
                    "background": false,
                    "detached": false,
                    "task": snap
                }))
            }
        }
        _ = tokio::time::sleep(Duration::from_secs(wait_seconds)) => {
            let snap = managed.snapshot(true, 30);
            tool_ok(json!({
                "task_id": snap.task_id,
                "status": snap.status,
                "background": true,
                "detached": false,
                "message": format!(
                    "同步耗时已超过 {} 秒，任务继续在后台运行。请调用 get_sync_task(task_id=\"{}\") 查询最新进度，或调用 control_sync_task 控制暂停/取消。",
                    wait_seconds, snap.task_id
                ),
                "task": snap
            }))
        }
        _ = request_cancel.cancelled() => {
            managed.cancel.cancel();
            managed.pause.resume();
            tool_err(
                format!("收到客户端取消请求，已通知同步任务 {} 优雅停止（已完成批次保留，后续可用 cursor_start='resume' 续跑）", managed.id),
                Some(json!({ "task_id": managed.id })),
            )
        }
    }
}

async fn handle_verify_sync(arguments: Value, policy: &ServerPolicy) -> Value {
    let args: VerifySyncArgs = match serde_json::from_value(arguments) {
        Ok(a) => a,
        Err(e) => return tool_err(format!("参数错误: {e}"), None),
    };
    let src = match resolve_conn(&args.source, policy.saved_connections_only) {
        Ok(c) => c,
        Err(e) => return tool_err(e, None),
    };
    let dst = match resolve_conn(&args.target, policy.saved_connections_only) {
        Ok(c) => c,
        Err(e) => return tool_err(e, None),
    };

    let source_schema = args.source_schema.trim().to_string();
    let target_schema = args
        .target_schema
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&source_schema)
        .to_string();
    if source_schema.is_empty() || args.tables.is_empty() {
        return tool_err("source_schema 和 tables 均不能为空", None);
    }

    let mut specs = Vec::with_capacity(args.tables.len());
    for item in args.tables {
        match item {
            VerifyTableInput::Name(name) => {
                let t = name.trim();
                if t.is_empty() {
                    return tool_err("表名不能为空", None);
                }
                specs.push(VerifyTableSpec {
                    src_schema: source_schema.clone(),
                    table: t.to_string(),
                    dst_schema: target_schema.clone(),
                    dst_table: t.to_string(),
                    start_id: None,
                    end_id: None,
                    filter: None,
                });
            }
            VerifyTableInput::Spec {
                table,
                dst_table,
                start_id,
                end_id,
                filter,
            } => {
                let t = table.trim();
                if t.is_empty() {
                    return tool_err("表名不能为空", None);
                }
                let dt = dst_table
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(t)
                    .to_string();
                specs.push(VerifyTableSpec {
                    src_schema: source_schema.clone(),
                    table: t.to_string(),
                    dst_schema: target_schema.clone(),
                    dst_table: dt,
                    start_id: normalize_opt_string(start_id),
                    end_id: normalize_opt_string(end_id),
                    filter: normalize_opt_string(filter),
                });
            }
        }
    }

    let mut sc = match connect_mysql(&src.config, "源库").await {
        Ok(c) => c,
        Err(e) => return tool_err(e, None),
    };
    let mut dc = match connect_mysql(&dst.config, "目标库").await {
        Ok(c) => c,
        Err(e) => {
            let _ = sc.disconnect().await;
            return tool_err(e, None);
        }
    };
    let res = verify::verify_tables(&mut sc, &mut dc, &specs, args.sample_size).await;
    let _ = sc.disconnect().await;
    let _ = dc.disconnect().await;

    match res {
        Ok(report) => tool_ok(json!({
            "source": src.label,
            "target": dst.label,
            "source_schema": source_schema,
            "target_schema": target_schema,
            "all_matched": report.all_matched,
            "report": report
        })),
        Err(e) => tool_err(format!("数据一致性校验失败: {e}"), None),
    }
}

async fn handle_diff_schema(arguments: Value, policy: &ServerPolicy) -> Value {
    let args: DiffSchemaArgs = match serde_json::from_value(arguments) {
        Ok(a) => a,
        Err(e) => return tool_err(format!("参数错误: {e}"), None),
    };
    let src = match resolve_conn(&args.source, policy.saved_connections_only) {
        Ok(c) => c,
        Err(e) => return tool_err(e, None),
    };
    let dst = match resolve_conn(&args.target, policy.saved_connections_only) {
        Ok(c) => c,
        Err(e) => return tool_err(e, None),
    };

    let source_schema = args.source_schema.trim().to_string();
    let target_schema = args
        .target_schema
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&source_schema)
        .to_string();
    if source_schema.is_empty() {
        return tool_err("source_schema 不能为空", None);
    }

    let mut specs = Vec::with_capacity(args.tables.len());
    for item in args.tables {
        match item {
            DiffTableInput::Name(name) => {
                let t = name.trim();
                if t.is_empty() {
                    return tool_err("表名不能为空", None);
                }
                specs.push(DiffTableSpec {
                    src_schema: source_schema.clone(),
                    table: t.to_string(),
                    dst_schema: target_schema.clone(),
                    dst_table: t.to_string(),
                });
            }
            DiffTableInput::Spec { table, dst_table } => {
                let t = table.trim();
                if t.is_empty() {
                    return tool_err("表名不能为空", None);
                }
                let dt = dst_table
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(t)
                    .to_string();
                specs.push(DiffTableSpec {
                    src_schema: source_schema.clone(),
                    table: t.to_string(),
                    dst_schema: target_schema.clone(),
                    dst_table: dt,
                });
            }
        }
    }

    let mut sc = match connect_mysql(&src.config, "源库").await {
        Ok(c) => c,
        Err(e) => return tool_err(e, None),
    };
    let mut dc = match connect_mysql(&dst.config, "目标库").await {
        Ok(c) => c,
        Err(e) => {
            let _ = sc.disconnect().await;
            return tool_err(e, None);
        }
    };

    let explicit = if specs.is_empty() {
        None
    } else {
        Some(specs.as_slice())
    };
    let opts = DiffOptions {
        ignore_collation: args.ignore_collation,
        include_extra_tables: args.include_extra_tables,
        include_ddl: args.include_ddl,
    };
    let res = schema_diff::diff_schema(&mut sc, &mut dc, &source_schema, &target_schema, explicit, &opts).await;
    let _ = sc.disconnect().await;
    let _ = dc.disconnect().await;

    match res {
        Ok(report) => tool_ok(json!({
            "source": src.label,
            "target": dst.label,
            "all_identical": report.all_identical,
            "report": report
        })),
        Err(e) => tool_err(format!("表结构对比失败: {e}"), None),
    }
}

fn handle_list_sync_tasks(arguments: Value, tasks: Arc<TaskManager>) -> Value {
    let args: ListSyncTasksArgs = match serde_json::from_value(arguments) {
        Ok(a) => a,
        Err(e) => return tool_err(format!("参数错误: {e}"), None),
    };
    let list = tasks.list_tasks(args.limit);
    tool_ok(json!({
        "count": list.len(),
        "tasks": list
    }))
}

fn handle_get_sync_task(arguments: Value, tasks: Arc<TaskManager>) -> Value {
    let args: GetSyncTaskArgs = match serde_json::from_value(arguments) {
        Ok(a) => a,
        Err(e) => return tool_err(format!("参数错误: {e}"), None),
    };
    match tasks.get_task(args.task_id.trim(), args.include_logs, args.log_limit) {
        Ok(snap) => tool_ok(json!({ "task": snap })),
        Err(e) => tool_err(e, None),
    }
}

fn handle_control_sync_task(arguments: Value, tasks: Arc<TaskManager>) -> Value {
    let args: ControlSyncTaskArgs = match serde_json::from_value(arguments) {
        Ok(a) => a,
        Err(e) => return tool_err(format!("参数错误: {e}"), None),
    };
    match tasks.control_task(args.task_id.trim(), args.action.trim()) {
        Ok(snap) => tool_ok(json!({
            "ok": true,
            "action": args.action,
            "task": snap
        })),
        Err(e) => tool_err(e, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_id_infers_custom_cursor_and_rejects_conflict() {
        let inferred = build_task_options(&OptionsInput {
            start_id: Some("1000".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(inferred.cursor_start, CursorStart::Custom);
        assert_eq!(inferred.start_id.as_deref(), Some("1000"));

        let err = build_task_options(&OptionsInput {
            cursor_start: Some(CursorStart::Resume),
            start_id: Some("1000".into()),
            ..Default::default()
        })
        .unwrap_err();
        assert!(err.contains("冲突"));
    }

    #[test]
    fn parses_mixed_table_inputs_and_detects_duplicate_target() {
        let inputs: Vec<TableInput> = serde_json::from_value(json!([
            "users",
            {
                "table": "orders",
                "dst_table": "orders_copy",
                "start_id": "500",
                "end_id": "900",
                "filter": "status = 1",
                "table_parallelism": 4
            }
        ]))
        .unwrap();

        let tasks = build_table_tasks("db_a", "db_b", &inputs).unwrap();
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks[0].table, "users");
        assert_eq!(tasks[0].dst_table, None);
        assert_eq!(tasks[1].table, "orders");
        assert_eq!(tasks[1].dst_table.as_deref(), Some("orders_copy"));
        assert_eq!(tasks[1].cursor_start, Some(CursorStart::Custom));
        assert_eq!(tasks[1].table_parallelism, Some(4));

        // 重复目标表应报错
        let dup: Vec<TableInput> = serde_json::from_value(json!(["orders", "orders"])).unwrap();
        assert!(build_table_tasks("db_a", "db_b", &dup).is_err());
    }

    #[test]
    fn read_only_policy_hides_write_tools() {
        let ro = ServerPolicy {
            read_only: true,
            ..Default::default()
        };
        let names: Vec<String> = list_tool_definitions(&ro)
            .into_iter()
            .map(|t| t.name)
            .collect();
        assert!(names.contains(&"list_connections".to_string()));
        assert!(names.contains(&"diff_schema".to_string()));
        assert!(names.contains(&"preflight_sync".to_string()));
        assert!(names.contains(&"verify_sync".to_string()));
        assert!(names.contains(&"get_sync_task".to_string()));
        assert!(!names.contains(&"sync_tables".to_string()));
        assert!(!names.contains(&"sync_schema".to_string()));
        assert!(!names.contains(&"control_sync_task".to_string()));
    }

    #[test]
    fn disable_truncate_blocks_global_and_per_table_truncate() {
        let policy = ServerPolicy {
            disable_truncate: true,
            ..Default::default()
        };
        let opts = TaskOptions {
            truncate_target: true,
            ..Default::default()
        };
        let tasks = build_table_tasks("a", "b", &[TableInput::Name("t".into())]).unwrap();
        assert!(check_truncate_policy(&policy, &tasks, &opts).is_err());

        let opts_safe = TaskOptions::default();
        let tasks_trunc: Vec<TableInput> =
            serde_json::from_value(json!([{ "table": "t", "truncate_target": true }])).unwrap();
        let parsed = build_table_tasks("a", "b", &tasks_trunc).unwrap();
        assert!(check_truncate_policy(&policy, &parsed, &opts_safe).is_err());
    }
}
