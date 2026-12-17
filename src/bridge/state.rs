// resolve_relative / resolve_alias 一并导出：oj build 的导入实化用**同一份探针**，
// 使 dev 与 release 对同一 specifier 命中同一文件（dev 能跑 release 炸的一类缺陷）。
// 模块索引：源码树 → 模块根 → 模块名 / URL 前缀。运行期（别名解析）与构建期（导入实化、
// 路由、检查）共用同一份发现结果，避免「dev 认、build 不认」的分叉。
/// 构造器 LIMIT 配置（`db_query:` 段；v0.1.20）——config 与装配层都要用。
// boot_runtime / spawn_runtime 供池外入口（oj test 运行时 / worker 线程）复用。
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use super::crypto::JwtCfg;
use super::db::DataAccessor;
use super::http::RequestInfo;
use super::kv::KVStore;
use super::module_scan::ModuleIndex;
use super::named_registry::NamedRegistry;
use super::plugin_loader::PluginInfo;
use super::query::QueryLimits;
use super::registry::SchemaRegistry;

use super::sessions::*;
use super::{op_driver_error, op_finish};

/// 模块执行上下文（P2 §5.3）：manifest 的 db/deps 声明 + 模块名 + 版本。
/// 装配期从 manifest.yaml 汇总，按模块目录绝对路径存入 StableState.modules；
/// 派发时 `run_module` 经 api_path 祖先目录命中后写入 `ReqState.module`
/// （+ `module_version`，`http.module` 的数据源）。
#[derive(Clone)]
pub struct ModuleCtx {
    pub name: String,
    /// manifest version：dev = src/<m>/manifest.yaml；release = dist/<m>-<v>/manifest.yaml。
    /// `http.module.version` 的数据源（装配期冻结，运行期不可变）。
    /// JS 可见面只经 `op_http_info` 显式投影——禁对本结构 derive Serialize（防 DTO 腐化）。
    pub version: String,
    /// manifest deps 声明的模块名集合（跨模块表访问守卫的放行依据）。
    pub deps: Arc<std::collections::HashSet<String>>,
    /// manifest db 绑定：Some(name) → 模块的 "default" 库调用重定向到该命名库。
    pub db: Option<String>,
}

/// 多租户 SQL 防护模式（tenant.sql_guard；装配期冻结进 StableState，首 run 前不可变）。
/// 反序列化在 config.rs（接受 bool true/false 与字符串 "off"/"warn"/"deny"）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SqlGuard {
    /// 不启用（默认）。
    #[default]
    Off,
    /// 仅告警（软过渡：注入照做、缺失/逃逸口不拒绝，eprintln 告警）。
    Warn,
    /// 缺租户条件即拒绝（fail-closed）。
    Deny,
}

/// StableState：跨请求共享、创建后不可变（内部句柄均为 Arc）。
/// 每代装配产物（v0.1.122 热装配）：SchemaRegistry 白名单 + ModuleCtx 表 + tenant 三旗标。
/// reload 换代的最小原子——registry 必须与 modules 同代（SQL 红线：动态标识符只来自
/// registry；分两次换会造出「新 modules + 旧 schema」瞬态，被本结构在类型上排除）。
pub struct PerGenAssembly {
    pub registry: Arc<SchemaRegistry>,
    pub modules: Arc<HashMap<String, ModuleCtx>>,
    /// tenant.sql_guard（随代：tenant 段真正可热更，构建/执法同代）。
    pub sql_guard: SqlGuard,
    /// 表归属守卫模式（P2 §5.3）：false=warn；true=deny。
    pub ownership_deny: bool,
    /// `db.asTenant` 开关（tenant.allow_as_tenant，v0.1.20）：默认 false。
    pub allow_as_tenant: bool,
}

/// 换代槽：单实例跨全部 Bridge/StableState 共享（Extras 穿参，reload_slot 同款）；
/// 读侧锁内 clone 外层 Arc 即出锁，不引 arc-swap（QPS 下无争用）。
pub type AssemblySlot = Arc<std::sync::RwLock<Arc<PerGenAssembly>>>;

impl StableState {
    /// 从命名 DB + Extras 构造共享 StableState（Bridge 池与 App::assemble_backend 单一构造点）。
    /// `extras.assembly` 为 Some 时直接复用共享换代槽；None 时用 `registry` + extras 回退字段包初代槽。
    pub fn from_extras(
        mut dbs: HashMap<String, Arc<dyn DataAccessor>>,
        kv: Arc<dyn KVStore>,
        loader: Option<Arc<super::module_loader::LoaderShared>>,
        registry: SchemaRegistry,
        extras: Extras,
    ) -> Arc<Self> {
        // 防御：无 "default" 键时取任一实例补位（JS 侧 db = DB("default")）。
        if !dbs.contains_key("default")
            && let Some(first) = dbs.values().next().cloned()
        {
            dbs.insert("default".to_string(), first);
        }
        // 跨请求事务会话：配置与注册表分开接（装配层可注入已存在的注册表，
        // 使热更前后同源——会话是进程级资源，不能因一次 reload 就重开表）。
        let db_session_cfg = extras
            .db_session
            .clone()
            .unwrap_or_else(|| Arc::new(super::db_policy::DbSessionSection::default()));
        let audit_section = extras.audit_section.clone().unwrap_or_default();
        let audit_store = extras
            .audit
            .clone()
            .unwrap_or_else(|| Arc::new(super::audit::AuditStore::new(&audit_section)));
        let tx_sessions = extras.tx_sessions.clone().unwrap_or_else(|| {
            Arc::new(super::db_session::TxSessionRegistry::new(
                (*db_session_cfg).clone(),
                audit_store.clone(),
            ))
        });
        let exec_sessions = extras.exec_sessions.clone().unwrap_or_default();
        let export_section = extras.export_section.clone().unwrap_or_default();
        let export_registry = extras
            .export_registry
            .clone()
            .unwrap_or_else(|| Arc::new(super::db_export::ExportRegistry::new(&export_section)));
        let import_section = extras.import_section.clone().unwrap_or_default();
        let import_registry = extras
            .import_registry
            .clone()
            .unwrap_or_else(|| Arc::new(super::db_import::ImportRegistry::new(&import_section)));
        let mgmt_section = extras
            .mgmt_section
            .clone()
            .unwrap_or_else(|| Arc::new(super::db_policy::MgmtSection::default()));
        let mgmt_axes = extras
            .mgmt_axes
            .clone()
            .unwrap_or_else(|| Arc::new(HashMap::new()));
        let mgmt = extras.mgmt.clone().unwrap_or_else(|| {
            Arc::new(super::mgmt::MgmtRegistry::new(
                mgmt_section.max_entries,
                mgmt_section.max_per_owner,
            ))
        });
        let predict_section = extras.predict_section.clone().unwrap_or_default();
        let predict_axes = extras
            .predict_axes
            .clone()
            .unwrap_or_else(|| Arc::new(HashMap::new()));
        let predict_cancelled = extras
            .predict_cancelled
            .clone()
            .unwrap_or_else(|| Arc::new(super::predict::CancelledTicketRegistry::new()));
        let vector_section = extras.vector_section.clone().unwrap_or_default();
        let vector_axes = extras
            .vector_axes
            .clone()
            .unwrap_or_else(|| Arc::new(HashMap::new()));
        let vector_progress = extras
            .vector_progress
            .clone()
            .unwrap_or_else(|| Arc::new(super::vector::VectorProgressRegistry::new()));
        let secret_keys = extras.secret_keys.clone();
        // 缺省（oj test / 嵌入式直构造）= disabled()：register 族全部
        // not_supported / plugin_missing，静态后端不受影响。
        let blob_dynamic = extras
            .blob_dynamic
            .clone()
            .unwrap_or_else(super::blob_dynamic::BlobDynamicRegistry::disabled);
        let blob_upload_limits = extras
            .blob_upload_limits
            .unwrap_or((1024 * 1024 * 1024, 5 * 1024 * 1024 * 1024));
        // 每代装配槽：装配层穿参（Extras.assembly，跨 Bridge 单实例）优先；
        // 缺省 = registry 参数 + Extras fallback 字段包初代（oj test / 嵌入式形态）。
        let assembly: AssemblySlot = match extras.assembly.clone() {
            Some(slot) => slot,
            None => Arc::new(std::sync::RwLock::new(Arc::new(PerGenAssembly {
                registry: Arc::new(registry),
                modules: extras.modules.clone(),
                sql_guard: extras.sql_guard,
                ownership_deny: extras.ownership_deny,
                allow_as_tenant: extras.allow_as_tenant,
            }))),
        };
        Arc::new(StableState {
            kv,
            dbs,
            assembly,
            loader,
            module_index: extras.module_index,
            seq_ensured: std::sync::Mutex::new(std::collections::HashSet::new()),
            blobs: extras
                .blobs
                .unwrap_or_else(|| Arc::new(super::blob::BlobRegistry::new())),
            bus: extras
                .bus
                .unwrap_or_else(|| Arc::new(super::bus::Bus::new())),
            es: extras.es,
            plugins: extras.plugins,
            db_override: extras.db_override,
            query_limits: extras.query_limits,
            sql_trace: extras.sql_trace,
            boot: extras.boot,
            input_contracts: extras.input_contracts,
            jwt: extras.jwt,
            oidc: extras.oidc,
            sso: extras.sso,
            kafkas: extras
                .kafkas
                .unwrap_or_else(|| Arc::new(NamedRegistry::new())),
            rabbits: extras
                .rabbits
                .unwrap_or_else(|| Arc::new(NamedRegistry::new())),
            tasks_flag: extras.tasks_flag,
            sql_memo: Mutex::new(HashMap::new()),
            mail: extras.mail,
            ldap: extras.ldap,
            db_access: extras.db_access.unwrap_or_default(),
            db_client: extras.db_client.unwrap_or_default(),
            db_session: db_session_cfg,
            client_dbs: extras
                .client_dbs
                .unwrap_or_else(|| Arc::new(super::client_db::ClientDbRegistry::new(16))),
            tx_sessions,
            audit_section,
            audit: audit_store,
            exec_sessions,
            export_section,
            export_registry,
            import_section,
            import_registry,
            mgmt_section,
            mgmt_axes,
            mgmt,
            predict_section,
            predict_axes,
            predict_cancelled,
            vector_section,
            vector_axes,
            vector_progress,
            secret_keys,
            blob_dynamic,
            blob_upload_limits,
            db_access_rt: extras
                .db_access_rt
                .unwrap_or_else(|| Arc::new(Mutex::new(HashMap::new()))),
            db_backend: extras
                .db_backend
                .unwrap_or_else(|| Arc::new(super::db_backend::DbBackendRegistry::builtin())),
            config_dir: extras
                .config_dir
                .unwrap_or_else(|| Arc::new(std::path::PathBuf::from("."))),
            vars: extras.vars,
            js_heap_limit: extras.js_heap_limit,
            fs: extras.fs,
            platform: extras.platform,
            exec: extras.exec,
            reload: extras.reload,
            dispatch: extras
                .dispatch
                .unwrap_or_else(|| Arc::new(super::dispatch_bridge::DispatchSlot::new())),
            generic_axes: extras.generic_axes.unwrap_or_default(),
            oj_info: extras
                .oj_info
                .unwrap_or_else(|| Arc::new(serde_json::json!({}))),
            work: extras.work,
            chrome: extras.chrome,
        })
    }

    /// 当前代快照（请求期持快照跨 await 安全；中毒按仓库惯例 into_inner）。
    pub fn assembly_snapshot(&self) -> Arc<PerGenAssembly> {
        self.assembly
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// 换代（reload commit 后调用；单指针赋值，读侧阻塞纳秒级）。
    pub fn swap_assembly(&self, next: PerGenAssembly) {
        *self.assembly.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(next);
    }
}

pub struct StableState {
    pub kv: Arc<dyn KVStore>,
    pub dbs: HashMap<String, Arc<dyn DataAccessor>>,
    /// 每代装配槽（v0.1.122 热装配）：registry + modules + tenant 三旗标打包，
    /// reload 在 commit 后单指针换代（读侧经 ReqState 快照，请求代际原子）。
    pub assembly: AssemblySlot,
    /// oj 模块加载配置（node_modules 回溯上界 + CJS require 的 project_root）。
    /// T9 装配注入；devserver 旧路径不配（裸 specifier / __ojRequire 不可用）。
    pub loader: Option<Arc<super::module_loader::LoaderShared>>,
    /// 模块索引（`--module-root` 递归发现的结果；None = 今日布局「src 根首层子目录 =
    /// 模块根」）。别名 `#/<name>/…` 首段按 `manifest.name` 在此查锚点。装配期冻结、只读。
    pub module_index: Option<Arc<ModuleIndex>>,
    /// blob 注册表（阶段 0 单后端形态：至多一个 "default"；阶段 1 命名多后端）。
    pub blobs: Arc<super::blob::BlobRegistry>,
    /// 事件总线（统一契约 `EventBroker`）：进程内 `Bus` 或分布式 Kafka/RabbitMQ；
    /// server 装配共享一个跨连接广播；缺省每 Bridge 自带进程内 Bus。
    pub bus: Arc<dyn super::bus::EventBroker>,
    /// ES 客户端（OJ-6）：es 配置存在时注入；否则 es.* 报 "es not configured"。
    pub es: Option<Arc<dyn super::es::EsBackend>>,
    /// 已装配插件自省信息（op_plugins 输出源；装配层注入）。
    pub plugins: Vec<PluginInfo>,
    /// 运行期默认库重定向（`oj test` 的 db.test；v0.1.20）。仅重定向字面 "default"。
    pub db_override: Option<String>,
    /// 构造器 LIMIT：隐式默认 + 显式硬顶（db_query 段，v0.1.20）。
    pub query_limits: QueryLimits,
    /// SQL 执行追踪配置（dev 日志 + 每请求画像；v0.1.51）。装配期冻结、只读。
    pub sql_trace: super::sql_trace::SqlTraceConfig,
    /// `db.nextSeq` 的「平台序列表已确保」缓存（键 = 库名；v0.1.24）：DDL 每个库只跑一次。
    /// **必须放在 Bridge 级**（不能是全局 static）——每个 Bridge 对应一份 DB 配置与连接池，
    /// 全局缓存会在「同一进程里多个独立库（含测试的内存库）」之间误判。
    pub seq_ensured: std::sync::Mutex<std::collections::HashSet<String>>,
    /// 命名 MQ 客户端（Kafka(name)/RabbitMQ(name) 数据源；spec 2026-09-07 §4）。
    /// 段未配置 = 空 registry（op_mq_has 恒 false → JS 侧 undefined）。
    pub kafkas: Arc<NamedRegistry<super::mq::MqInstance>>,
    pub rabbits: Arc<NamedRegistry<super::mq::MqInstance>>,
    /// 任务上下文标志（评审 M2/N：任务 Bridge 注 Some，HTTP/WS Bridge 注 None）。
    pub tasks_flag: Option<Arc<AtomicBool>>,
    /// 裸 SQL 表名提取 memo（守卫热路径缓存；键 = SQL 原文）。
    pub sql_memo: Mutex<HashMap<String, Arc<Vec<String>>>>,
    /// PR-4：单 isolate 堆限额（字节）；None = 不限额（测试/嵌入式默认）。
    /// 生产装配恒 Some（server.js_heap_limit_bytes，默认 256 MiB）。
    pub js_heap_limit: Option<usize>,
    /// ext_boot 模块 specifier（装配期冻结的 `file://…?v=<mtime>`）；None = 无 boot。
    /// 每个新 JsRuntime 创建后加载执行一次（见 `super::runtime::RuntimePool::checkout`）。
    pub boot: Option<String>,
    /// jwt 配置（装配层从 config.auth 构建）；None = jwt.* 报 "jwt not configured"。
    pub jwt: Option<Arc<JwtCfg>>,
    /// OIDC 配置态（装配层从 config.oidc 构建）；None = oidc.* 报 "oidc not configured"。
    pub oidc: Option<Arc<super::oidc::OidcState>>,
    /// HTTP 表单 / CAS SSO 提供者（v0.1.61，`http_sso:` 段）。None =
    /// `sso.providers` 报 "http sso not configured"。
    pub sso: Option<Arc<serde_json::Value>>,
    /// mail 后端（装配层按 smtp: 段 + oj-mail 插件注入）；None = mail.* 报 "mail not configured"。
    pub mail: Option<Arc<dyn super::mail::MailBackend>>,
    /// ldap 后端（装配层按 ldap: 段 + oj-ldap 插件注入）；None = ldap.* 报 "ldap not configured"。
    pub ldap: Option<Arc<dyn super::ldap::LdapBackend>>,
    /// db 访问控制策略表（config `db_access:` 段，v0.1.89）：键 = db 别名，
    /// `defaults` 兜底未声明的库。装配期冻结、只读。
    pub db_access: Arc<super::db_policy::DbAccessSection>,
    /// 动态数据源登记配置段（`db_client:`，L3 v0.1.91）：登记门（谁能建连接）。
    /// 装配期冻结、只读。
    pub db_client: Arc<super::db_policy::DbClientSection>,
    /// 跨请求事务会话配置段（`db_session:`，L7 v0.1.95）。缺省 enabled=false
    /// （与升级前完全一致：无跨请求事务能力）。装配期冻结、只读。
    pub db_session: Arc<super::db_policy::DbSessionSection>,
    /// 运行期动态数据源注册表（L3 v0.1.91）：壳 `Arc` 不可变、内部 `Mutex` 变动，
    /// 与 `reload: Arc<OnceLock>` 同哲学，不破 StableState 不可变红线。
    pub client_dbs: Arc<super::client_db::ClientDbRegistry>,
    /// 跨请求事务会话注册表（L7 v0.1.95，U-4）：壳 `Arc` 不可变、内部 `Mutex` 变动。
    /// **进程级生命周期**：热更沿用同一 `StableState`（`app::reuse_backend` 只
    /// clone `stable`），故会话跨热更存活（这是「跨请求」的应有语义）；配置变更走
    /// `restart_pending`（不与存活会话打架）。
    pub tx_sessions: Arc<super::db_session::TxSessionRegistry>,
    /// 安全审计配置段（U-9 v0.1.98，`audit:`）：`audit.query` 的读取门在查询时用。
    pub audit_section: Arc<super::db_policy::AuditSection>,
    /// 安全审计存储（U-9 v0.1.98）：统一事件出口的进程内有界环形缓冲。热更存活
    /// （装配层注入同一 Arc，与 tx_sessions 同款）。
    pub audit: Arc<super::audit::AuditStore>,
    /// 任务式导出（U-18 v0.1.104）：配置段 + 进程级任务登记表（配额/进度/状态机）。
    /// None 缺省 = 段落缺省值 + 新表（与 exec_sessions 同款生命周期）。
    pub export_section: Arc<super::db_policy::DbExportSection>,
    pub export_registry: Arc<super::db_export::ExportRegistry>,
    /// 任务式批量导入（REQ-12 v0.1.115）：配置段 + 进程级任务登记表（配额/进度/状态机）。
    /// None 缺省 = 段落缺省值 + 新表（与 export 同款生命周期，热更存活）。
    pub import_section: Arc<super::db_policy::DbImportSection>,
    pub import_registry: Arc<super::db_import::ImportRegistry>,
    /// 执行登记表（U-5 v0.1.96）：`db.cancel(executionId)` 的跨请求路由表。
    /// 进程级生命周期（热更存活），无配置段（取消判权只看归属主体）。
    pub exec_sessions: Arc<super::db_exec::ExecRegistry>,
    /// blob 动态后端注册表（REQ-A，v0.1.147）：进程级生命周期（热更存活；exec_sessions
    /// 同款注入），租户作用域命名后端 + secretRef 宿主解封 + SSRF 底线。旋钮与工厂在
    /// 装配期冻结（blob 段 restart_pending）。
    pub blob_dynamic: Arc<super::blob_dynamic::BlobDynamicRegistry>,
    /// 上传上限（REQ-F，v0.1.147）：(直传 PUT 硬顶 = server.blob_upload_max_bytes，
    /// 单 part 咨询值 = blob.upload_part_max_bytes)。multipart 走预签名不经宿主，
    /// 后者为咨询值；装配期冻结。
    pub blob_upload_limits: (u64, u64),
    /// 管理面配置段（U-15）+ 装配期收编的泛型轴（**不进** `axis()` 公开面）+ 运行期登记表。
    pub mgmt_section: Arc<super::db_policy::MgmtSection>,
    pub mgmt_axes: super::generic_axis::GenericAxisRegistry,
    pub mgmt: Arc<super::mgmt::MgmtRegistry>,
    /// 预测合规网关（REQ-PREDICT v0.1.145）：`predict:` 段 + 装配期收编的引擎轴
    /// （`axis == cfg.predict.axis` 的泛型轴，**不进** `axis()` 公开面——特权旁路
    /// 封堵）。策略空表 = 一切 dataScope/consent 被拒（fail-closed）。
    pub predict_section: Arc<super::predict::PredictSection>,
    pub predict_axes: super::generic_axis::GenericAxisRegistry,
    /// PREDICT 取消票据注册表（阶段 3）：run 登记归属、cancel 置位、迟到结果丢弃。
    /// 装配期随 StableState 冻结（壳 Arc 不可变、内部 Mutex 可变）。
    pub predict_cancelled: Arc<super::predict::CancelledTicketRegistry>,
    /// 向量网关（REQ-HNSW v0.1.159，D1=A）：`vector:` 段 + 装配期收编的后端轴
    /// （`axis == cfg.vector.axis`，不进 `axis()` 公开面——特权旁路封堵）。
    pub vector_section: Arc<super::vector::VectorSection>,
    pub vector_axes: super::generic_axis::GenericAxisRegistry,
    /// 向量进度票据注册表（进程级共享，跨 Bridge 同源）。
    pub vector_progress: Arc<super::vector::VectorProgressRegistry>,
    /// 运行期凭据密钥（U-10 v0.1.101）：`secret.seal/open` 的装配期数据源。
    /// None = 无密钥装配（op 层 fail-closed）。私钥**永不出 Rust 边界**。
    pub secret_keys: Option<Arc<crate::secret::RuntimeKeys>>,
    /// 运行期动态授权表（U-1 v0.1.93）：壳 `Arc` 不可变、内部 `Mutex` 变动，不破红线。
    /// 仅作用于「动态登记别名」（client_dbs 命中且非 config `db_access.by_db` 声明）：
    /// grant 写入、revoke 移除；静态 config 兜底不受其影响（防运行时提权覆盖 config 的 deny）。
    pub db_access_rt: Arc<Mutex<HashMap<String, super::db_policy::DbAccess>>>,
    /// 运行期连接工厂（与装配期同集：内置 sqlite/memory + 插件 mysql/postgres）。
    pub db_backend: Arc<super::db_backend::DbBackendRegistry>,
    /// sqlite 相对路径归一基准（connect DSN 用）；断言期 = config 目录。
    pub config_dir: Arc<std::path::PathBuf>,
    /// 部署期常量（config `vars:` 段，v0.1.25）：`vars.get(name)` 的唯一数据源。
    /// **fail-closed**：只有这里声明的键可读（空表 = 全 null）。装配期冻结、只读。
    pub vars: Arc<HashMap<String, String>>,
    /// 入参契约（v0.1.44）：键 = (api 文件绝对路径, js 方法名)。
    /// None = 校验关闭；Some(空表) = 无 handler 声明契约（当前全默认）。
    pub input_contracts: Option<Arc<std::sync::RwLock<crate::contract::InputContractRegistry>>>,
    /// 本地文件系统授权（config `fs:` 段；v0.1.53）；None = fs.* 报 PermissionDenied。
    pub fs: Option<Arc<super::fs::FsGrant>>,
    /// 平台特权授权（config `platform:` 段，ojm 批次）；None = 平台 API 恒
    /// "platform not configured"。见 [`super::platform::PlatformGrant`] 与 [`super::platform::assert_platform`]。
    pub platform: Option<Arc<super::platform::PlatformGrant>>,
    /// exec 授权（config `platform.exec:` 段；阶段 3 `exec.run` 消费）；
    /// None = exec 恒 NotCapable。
    pub exec: Option<Arc<super::platform::ExecGrant>>,
    /// 热更触发槽（ojm PR-3）：`oj serve` 装配期后填的 executor 闭包；槽空 =
    /// 非 serve 形态（`oj test` / 嵌入式）→ op 报 `reload not available`。
    /// 槽指针构造期冻结、内容后填（不触 `Arc::get_mut` 红线）；桥池多实例
    /// 共享同一槽（同一 `Arc<OnceLock>`），每代热更重建桥后依旧有效。
    pub reload: Arc<super::reload_bridge::ReloadSlot>,
    /// `bridge.call()` 派发槽（v0.1.131）：serve 装配期后填 hook；槽空 =
    /// 裸嵌入式（不经 App 的 Bridge）→ op 报 `dispatch not available`。
    /// `oj test` 经 `App::from_config` 同样装配，可用。同 reload 的解环惯例。
    pub dispatch: Arc<super::dispatch_bridge::DispatchSlot>,
    /// 泛型轴注册表（插件自报的非类型化轴；bootstrap `axis(name)` 的数据源）。
    /// 空表 = 无泛型轴，`axis(name).op()` 报 unknown axis 并列可用轴名。
    pub generic_axes: super::generic_axis::GenericAxisRegistry,
    /// ojInfo() 数据源（与 `oj info` CLI 同源的 OjInfo 经 serde_json::to_value 固化；
    /// v0.1.54）。装配期已脱敏（config 只含段名/键名，值一律不出）——**注入即公开**，
    /// op 层不得附加任何值。
    pub oj_info: Arc<serde_json::Value>,
    /// worker plane 管理器（v0.1.149 P0）：`new Worker` 的 spawn/post/recv/terminate
    /// 数据面。None = 未配置（op 层 fail-closed）。
    pub work: Option<Arc<super::work_pool::WorkerManager>>,
    /// chrome plane 管理器（REQ-U7a v0.1.153 P4）：`chrome.*` 四原语的进程级单例
    /// 数据面。None = 未注入（op 层 fail-closed，冻结 NoChrome 文案）。
    pub chrome: Option<Arc<super::cdp::ChromeManager>>,
}

/// bridge 可选能力注入（构造期一次）。
#[derive(Default, Clone)]
pub struct Extras {
    /// 模块索引（`--module-root` 递归发现结果）；缺省 None = 今日布局（别名按目录名解析）。
    pub module_index: Option<Arc<ModuleIndex>>,
    /// None = 零后端（blob.* 报 notConfigured）。
    pub blobs: Option<Arc<super::blob::BlobRegistry>>,
    /// Some = 共享总线（server 跨连接广播）；None = 每 Bridge 自带新 Bus（进程内）。
    pub bus: Option<Arc<dyn super::bus::EventBroker>>,
    /// Some = ES 客户端；None = es.* 未配置报错。
    pub es: Option<Arc<dyn super::es::EsBackend>>,
    /// 已装配插件自省信息（op_plugins 数据源；装配层注入）。
    pub plugins: Vec<PluginInfo>,
    /// 模块执行上下文（§5.3；缺省空表 = 守卫不设防）。槽 Some 时仅作初代 fallback 源。
    pub modules: Arc<HashMap<String, ModuleCtx>>,
    /// 每代装配槽（v0.1.122 热装配）：Some = 装配层穿参的共享槽（跨 Bridge 单实例）；
    /// None = 由 registry 参数 + 上述 fallback 字段包新槽（oj test / 嵌入式）。
    pub assembly: Option<AssemblySlot>,
    /// 表归属守卫 deny 模式（缺省 false = warn）。
    pub ownership_deny: bool,
    /// 多租户 SQL 防护模式（缺省 Off = 不设防）。
    pub sql_guard: SqlGuard,
    /// `db.asTenant` 开关（缺省 false = 关闭）。
    pub allow_as_tenant: bool,
    /// 默认库重定向（`oj test` 注入；None = 用 default）。
    pub db_override: Option<String>,
    /// 构造器 LIMIT（缺省 = 内置默认 100 / 硬顶 1000）。
    pub query_limits: QueryLimits,
    /// SQL 执行追踪配置（缺省关；app 装配按 dev/release + config 决定）。
    pub sql_trace: super::sql_trace::SqlTraceConfig,
    /// ext_boot 模块 specifier（装配期冻结的 `file://…?v=<mtime>`）；None = 无 boot。
    pub boot: Option<String>,
    /// jwt 配置（装配层从 config.auth 构建）；None = jwt.* 报 "jwt not configured"。
    pub jwt: Option<Arc<JwtCfg>>,
    /// OIDC 配置态（装配层从 config.oidc 构建）；None = oidc.* 报 "oidc not configured"。
    pub oidc: Option<Arc<super::oidc::OidcState>>,
    /// HTTP 表单 / CAS SSO 提供者（v0.1.61，`http_sso:` 段）。None =
    /// `sso.providers` 报 "http sso not configured"。
    pub sso: Option<Arc<serde_json::Value>>,
    /// mail 后端（装配层构造 `super::mail::FfiMailBackend`）；None = mail.* 未配置报错。
    /// 注入时构造期一并挂 `deliver("mail.result")` 路由（见 `super::mail::install_mail_deliver`）。
    pub mail: Option<Arc<dyn super::mail::MailBackend>>,
    /// ldap 后端（装配层构造 `super::ldap::FfiLdapBackend`）；None = ldap.* 未配置报错。
    pub ldap: Option<Arc<dyn super::ldap::LdapBackend>>,
    /// 命名 MQ 客户端（None = 空 registry，Kafka/RabbitMQ(name) → undefined）。
    pub kafkas: Option<Arc<NamedRegistry<super::mq::MqInstance>>>,
    pub rabbits: Option<Arc<NamedRegistry<super::mq::MqInstance>>>,
    /// 任务上下文标志（Some 仅注入任务 Bridge，评审 M2）。
    pub tasks_flag: Option<Arc<AtomicBool>>,
    /// db 访问控制策略表（`db_access:` 段）；None = 空表（全库不设防，与升级前一致）。
    pub db_access: Option<Arc<super::db_policy::DbAccessSection>>,
    /// 动态数据源登记配置段（`db_client:`，L3 v0.1.91）。None = 默认（enabled=false）。
    pub db_client: Option<Arc<super::db_policy::DbClientSection>>,
    /// 跨请求事务会话配置段（`db_session:`，L7 v0.1.95）。None = 默认（enabled=false）。
    pub db_session: Option<Arc<super::db_policy::DbSessionSection>>,
    /// 跨请求事务会话注册表（装配层构造后注入，以便热更前后同源）。
    /// None = 按 `db_session` 配置现造一个（`oj test` / 嵌入式路径）。
    pub tx_sessions: Option<Arc<super::db_session::TxSessionRegistry>>,
    /// 安全审计段与存储（装配层构造后注入，以便热更前后同源）。None = 缺省段 + 新存储。
    pub audit_section: Option<Arc<super::db_policy::AuditSection>>,
    pub audit: Option<Arc<super::audit::AuditStore>>,
    /// 执行登记表（装配层构造后注入，以便热更前后同源）。None = 进程内新表。
    pub exec_sessions: Option<Arc<super::db_exec::ExecRegistry>>,
    /// blob 动态后端注册表（REQ-A）。None = 进程内新空表（禁用旋钮，`oj test` 路径）。
    pub blob_dynamic: Option<Arc<super::blob_dynamic::BlobDynamicRegistry>>,
    /// 上传上限（REQ-F）。None = (1 GiB, 5 GiB) 缺省（直传 PUT 硬顶，单 part 咨询值）。
    pub blob_upload_limits: Option<(u64, u64)>,
    /// 任务式导出段 + 登记表（U-18 v0.1.104，`db_export:`）。None = 段落缺省 + 新表。
    pub export_section: Option<Arc<super::db_policy::DbExportSection>>,
    pub export_registry: Option<Arc<super::db_export::ExportRegistry>>,
    /// 任务式批量导入段 + 登记表（REQ-12 v0.1.115，`db_import:`）。None = 段落缺省 + 新表。
    pub import_section: Option<Arc<super::db_policy::DbImportSection>>,
    pub import_registry: Option<Arc<super::db_import::ImportRegistry>>,
    /// 管理面（U-15）：段 + 收编轴 + 登记表。None = 缺省。
    pub mgmt_section: Option<Arc<super::db_policy::MgmtSection>>,
    pub mgmt_axes: Option<super::generic_axis::GenericAxisRegistry>,
    pub mgmt: Option<Arc<super::mgmt::MgmtRegistry>>,
    /// 预测合规网关（REQ-PREDICT v0.1.145）。None = 缺省段 + 空收编表（全拒）。
    pub predict_section: Option<Arc<super::predict::PredictSection>>,
    pub predict_axes: Option<super::generic_axis::GenericAxisRegistry>,
    /// PREDICT 取消票据注册表（阶段 3）。进程级共享（run 登记 / cancel 置位 / 迟到结果丢弃
    /// 跨 Bridge 同源）——装配期注入同一 Arc；None = 缺省新建（oj test / 嵌入式）。
    pub predict_cancelled: Option<Arc<super::predict::CancelledTicketRegistry>>,
    /// 向量网关（REQ-HNSW v0.1.159）。None = 缺省段 + 空收编表（全拒）。
    pub vector_section: Option<Arc<super::vector::VectorSection>>,
    pub vector_axes: Option<super::generic_axis::GenericAxisRegistry>,
    /// 进度票据注册表进程级共享；None = 缺省新建（oj test / 嵌入式）。
    pub vector_progress: Option<Arc<super::vector::VectorProgressRegistry>>,
    /// 运行期凭据密钥（U-10 v0.1.101，`secret.seal/open`）。None = 装配无密钥，
    /// 两个 op fail-closed（报 not configured）。
    pub secret_keys: Option<Arc<crate::secret::RuntimeKeys>>,
    /// 运行期动态数据源注册表（L3 v0.1.91）。None = 空 registry。
    pub client_dbs: Option<Arc<super::client_db::ClientDbRegistry>>,
    /// 运行期动态授权表（U-1 v0.1.93）。None = 空表（全库按 config 静态策略）。
    pub db_access_rt: Option<Arc<Mutex<HashMap<String, super::db_policy::DbAccess>>>>,
    /// 运行期连接工厂（含插件 mysql/postgres）。None = 内置 builtin（sqlite/memory）。
    pub db_backend: Option<Arc<super::db_backend::DbBackendRegistry>>,
    /// sqlite 相对路径归一基准（connect 用）。None = 当前目录。
    pub config_dir: Option<Arc<std::path::PathBuf>>,
    /// 部署期常量（config `vars:` 段，v0.1.25）；缺省空表 = `vars.get` 恒 null。
    pub vars: Arc<HashMap<String, String>>,
    /// PR-4 单 isolate 堆限额（字节）；None = 不限额（测试/嵌入式默认）。
    pub js_heap_limit: Option<usize>,
    /// 入参契约注册表（v0.1.44）；None = 不校验（缺省；Extras 是 Default 的，
    /// 故未显式注入的 Bridge 一律不设防，行为与升级前一致）。
    pub input_contracts: Option<Arc<std::sync::RwLock<crate::contract::InputContractRegistry>>>,
    /// 本地文件系统授权（config `fs:` 段；v0.1.53）；None = fs.* 双轴 deny
    /// （PermissionDenied）。只读语义见 [`super::fs::FsGrant`]。
    pub fs: Option<Arc<super::fs::FsGrant>>,
    /// 平台特权授权（config `platform:` 段，ojm 批次）；None = assert_platform 恒
    /// "platform not configured"。见 [`super::platform::PlatformGrant`]。
    pub platform: Option<Arc<super::platform::PlatformGrant>>,
    /// exec 授权（config `platform.exec:` 段；阶段 3 消费）；None = exec 恒 NotCapable。
    pub exec: Option<Arc<super::platform::ExecGrant>>,
    /// 热更触发槽（ojm PR-3）：缺省空槽 = `server.reloadConfig` 报
    /// `reload not available`（Extras 是 Default 的，`oj test` / 嵌入式零接线
    /// 即 fail-closed）。`oj serve` 装配层传入共享槽 Arc 并在 ReloadState
    /// 就绪后 `set`（槽位后填，照搬 `ReloadState::set_executor` 解环惯例）。
    pub reload: Arc<super::reload_bridge::ReloadSlot>,
    /// `bridge.call()` 派发槽（v0.1.131）：缺省空槽 = op 报
    /// `dispatch not available`。`oj serve` / `oj test` 装配层（`App::from_config`
    /// → `app_with_exec`）传入共享槽并 set hook；裸嵌入式维持空槽（fail-closed）。
    pub dispatch: Option<Arc<super::dispatch_bridge::DispatchSlot>>,
    /// 泛型轴注册表（None = 空 registry，`axis(name)` 一律报 unknown axis——与
    /// vars 同哲学：未注入 = 空表而非 None）。
    pub generic_axes: Option<super::generic_axis::GenericAxisRegistry>,
    /// ojInfo() 数据源（None = 空对象 {}，与 vars 同哲学：未注入 = 空表而非 None；
    /// 值在装配层已脱敏，此处只接固化 JSON）。
    pub oj_info: Option<Arc<serde_json::Value>>,
    /// worker plane 管理器（v0.1.149 P0）。None = `new Worker` 抛
    /// `worker plane not configured`（serve 路径接线在后续任务；probe/测试直接构造）。
    pub work: Option<Arc<super::work_pool::WorkerManager>>,
    /// chrome plane 管理器（REQ-U7a v0.1.153 P4）。None = `chrome.*` 报冻结 NoChrome
    /// 文案（装配层恒注入进程级单例；None 仅裸嵌入式/测试缺省）。
    pub chrome: Option<Arc<super::cdp::ChromeManager>>,
}

/// ReqState：每请求可变状态（存在 OpState 中，checkout 时整体重置）。
/// 不 derive Clone：含活跃事务（ActiveTx 不可复制，clone 掉事务句柄就是漏回滚）。
#[derive(Default)]
pub struct ReqState {
    pub req: RequestInfo,
    pub response: Option<Vec<u8>>,
    pub status: u16,
    /// `json.raw` 置位（v0.1.110）：body 是裸 JSON、无 `{code,msg,data}` 信封——
    /// MCP/JSON-RPC 的结果映射据此豁免信封检测（raw 业务数据恰好带
    /// code/msg/data 键时不得误判成错误信封）。
    pub raw: bool,
    /// 响应头（有序、可重名——Set-Cookie 合法重复；写回时按名去重语义见 server capture_response）。
    pub headers: Vec<(String, String)>,
    pub done: bool,
    /// 活跃事务（db.tx；每请求至多一个，reset 时丢弃 = drop 自带回滚）。
    pub tx: Option<Arc<super::db::ActiveTx>>,
    /// 已绑定的**跨请求事务会话** id（L7 v0.1.95；`db.session.attach` 写入）。
    /// 只存 id、句柄留在 `StableState.tx_sessions`——会话的生命周期与请求无关，
    /// 请求结束不得回滚它（这正是跨请求事务存在的理由）。
    pub session: Option<String>,
    /// WS 帧循环专用：ws.send 收集（处理器结束后按序写出，先于信封响应）。
    pub ws_sends: Vec<WsSend>,
    /// WS 帧循环专用：ws.close(code?, reason?) → 本帧结束后关闭（v0.1.140；v0.1.147
    /// 注释更正：无参调用 op 层映射为 Some((1000, ""))——JS 面 None 不可达，None 仅是
    /// 内部缺省值；显式码只放行 1000 与 4000-4999）。
    pub ws_close: Option<(u16, String)>,
    /// WS 帧收尾（帧池 spec 2026-09-09）：dispatcher `finally` 把 `__sess` 快照交还
    /// （sess.state 外置 Rust 会话表的回传通道；None = 本帧未触发 finally 兜底）。
    pub ws_sess: Option<serde_json::Value>,
    /// 本请求所属模块名（§5.3 执行上下文；run_module 按目录命中注入；None = 无上下文）。
    pub module: Option<String>,
    /// 本请求所属模块版本（与 module 同点注入，唯一写点在 checkout_reset；
    /// `http.module.version` 的数据源；None = 无上下文）。
    pub module_version: Option<String>,
    /// `new Worker` spec 的目录锚（v0.1.150 P1a T5）：任务 / exec 脚本等无模块上下文
    /// 的 driver 由入口注入**入口文件自身目录**；模块 handler 走 ModuleCtx 反查
    /// （两者皆缺 = op 报需目录锚错误）。reset 即失效。
    pub base_dir: Option<std::path::PathBuf>,
    /// 本请求钉住的装配快照（v0.1.122 热装配）：checkout_reset 唯一写点，与 module
    /// 同源取自 run_module 先取的快照——同请求内多次读持同一代，请求中途换代不混代。
    /// 读点：guard/query/db_import 的 registry、modules、tenant 旗标。
    pub assembly: Option<Arc<PerGenAssembly>>,
    /// db.asSystem() 逃生口：本请求以系统身份绕过租户防护（reset 即失效；
    /// sql_guard 活跃时调用处记审计日志）。默认 false。
    pub system: bool,
    /// 流式响应（v0.1.35）：`json.stream()`/`json.sse()` 开流时写入器 `tx` 与配对接收端 `rx`。
    /// `rx` 在 `read_capture` 时移入 `Capture.stream`，与 isolate 生命周期解耦；isolate
    /// 归还池不依赖流是否已写完（数据通道归 `Capture` 所有，由 server 排空）。
    /// 用 `RefCell` 包裹以便 `read_capture` 在「OpState 已被共享借用」的帧池路径下仍可取走
    /// （baseline 的 `read_capture` 走共享借用，帧池 worker 持有该借用跨调用）。
    pub stream_tx: std::cell::RefCell<Option<tokio::sync::mpsc::UnboundedSender<bytes::Bytes>>>,
    pub stream_rx: std::cell::RefCell<Option<tokio::sync::mpsc::UnboundedReceiver<bytes::Bytes>>>,
    /// SSE 心跳停止信号（仅 `json.sse()` 开流时存在）；`op_stream_end`/`read_capture` 触发，
    /// 让心跳任务（持有 `stream_tx` 克隆）干净退出并关闭流。
    pub stream_heartbeat_stop: std::cell::RefCell<Option<std::sync::Arc<tokio::sync::Notify>>>,
    /// PR-2 Phase A：`db.stream` 每请求流注册表（keyed by stream_id）。pump 持有 Arc 克隆推数据，
    /// `op_db_stream_next` 拉取；`reset` 换全新 Arc，旧 Arc 由仍存活的 pump 持有至排空，互不串。
    pub(crate) db_streams: std::sync::Arc<super::db::DbStreamRegistry>,
    /// SQL 执行追踪画像（v0.1.51）：本请求累计的 SQL 事件，dev 信封 `_sql` 与
    /// `db.sqlProfile()` 的数据源；`reset` 时清空。
    pub sql_profile: super::sql_trace::SqlProfile,
    /// http 快照 memo 的失效代数（perf）：`reset` 及请求中途改 `req` 的 op
    /// （op_db_as_tenant）自增。bootstrap 的 http Proxy 据此判断 memo 是否过期，
    /// 让 `http.*` 属性访问从「每次全量快照」降为「一次 smi fast op + memo 命中」。
    pub epoch: u32,
    /// 模块执行 driver 的异常回传（perf F2）：`__ojRun`（bootstrap）catch 后经
    /// op_driver_error 存入；run_side_driver 据此映射 RunError::Core。语义等价于
    /// 旧 side-module 路径的 mod_evaluate 错误（500 + 消息），但免每请求 module 装载。
    pub driver_error: Option<String>,
}

impl ReqState {
    /// 重置为初始态，写入新请求的上下文。
    pub fn reset(&mut self, req: RequestInfo) {
        self.req = req;
        self.epoch = self.epoch.wrapping_add(1);
        self.response = None;
        self.raw = false;
        self.status = 200;
        self.headers.clear();
        self.done = false;
        self.tx = None;
        self.session = None;
        self.ws_sends.clear();
        self.ws_close = None;
        self.ws_sess = None;
        self.module = None;
        self.module_version = None;
        self.base_dir = None;
        self.assembly = None;
        self.system = false;
        self.stream_tx.borrow_mut().take();
        self.stream_rx.borrow_mut().take();
        self.stream_heartbeat_stop.borrow_mut().take();
        self.db_streams = std::sync::Arc::new(super::db::DbStreamRegistry::default());
        self.sql_profile = super::sql_trace::SqlProfile::default();
        self.driver_error = None;
    }
}

deno_core::extension!(
    bridge_ext,
    ops = [
        op_finish,
        op_driver_error,
        super::json::op_json_ok,
        super::json::op_json_fail,
        super::json::op_json_header,
        super::json::op_json_raw,
        super::json::op_json_redirect,
        super::stream::op_json_stream_open,
        super::stream::op_stream_write,
        super::stream::op_stream_write_bytes,
        super::stream::op_stream_end,
        super::http::op_http_info,
        super::http::op_http_epoch,
        super::http::op_http_file,
        super::http::op_http_body_bytes,
        super::kv::op_kv_get,
        super::kv::op_kv_set,
        super::kv::op_kv_del,
        super::kv::op_kv_expire,
        super::kv::op_kv_incr,
        super::kv::op_kv_cas,
        super::kv::op_kv_setnx,
        super::kv::op_kv_getset,
        super::db::op_db_has,
        super::db::op_db_allowed,
        super::db::op_db_as_system,
        super::db::op_db_as_tenant,
        super::db_query::op_db_query,
        super::db_query::op_db_exec,
        super::db_query::op_db_query_begin,
        super::db_query::op_db_exec_begin,
        super::db_query::op_db_call_poll,
        super::db_query::op_db_query_take,
        super::db_query::op_db_exec_take,
        super::db_ddl::op_db_ddl_diff,
        super::db_explain::op_db_explain,
        super::db_seq::op_db_next_seq,
        super::db::op_db_sql_profile,
        super::db_tx::op_db_tx_begin,
        super::db_tx::op_db_tx_commit,
        super::db_tx::op_db_tx_rollback,
        super::db_stream::op_db_stream_open,
        super::db_stream::op_db_stream_next,
        super::db_stream::op_db_stream_info,
        super::db_export::op_db_export,
        super::db_export::op_db_export_status,
        super::db_export::op_db_export_cancel,
        super::db_import::op_db_import,
        super::db_import::op_db_import_status,
        super::db_import::op_db_import_cancel,
        super::db_stream::op_db_stream_close,
        super::db_stream::op_db_stream_abort,
        super::query::op_db_query_build,
        super::query::op_db_query_sql,
        super::db::op_db_dialect,
        super::db::op_db_describe,
        super::db_introspect::op_db_list_tables,
        super::db_introspect::op_db_list_schemas,
        super::db_introspect::op_db_list_databases,
        super::db_introspect::op_db_list_columns,
        super::db_introspect::op_db_list_indexes,
        super::db_introspect::op_db_list_foreign_keys,
        super::db_introspect::op_db_catalog,
        super::client_db::op_db_client_register,
        super::client_db::op_db_client_test,
        super::client_db::op_db_client_delete,
        super::client_db::op_db_client_re_register,
        super::client_db::op_db_client_list,
        super::client_db::op_db_client_has,
        super::client_db::op_db_access_grant,
        super::client_db::op_db_access_revoke,
        super::client_db::op_db_epoch,
        super::db_exec::op_db_cancel,
        super::audit::op_audit_query,
        super::mgmt::op_mgmt_register,
        super::mgmt::op_mgmt_delete,
        super::mgmt::op_mgmt_list,
        super::mgmt::op_mgmt_has,
        super::mgmt::op_mgmt_call,
        super::secret_axis::op_secret_seal,
        super::secret_axis::op_secret_open,
        super::db_session::op_db_session_begin,
        super::db_session::op_db_session_attach,
        super::db_session::op_db_session_detach,
        super::db_session::op_db_session_query,
        super::db_session::op_db_session_exec,
        super::db_session::op_db_session_commit,
        super::db_session::op_db_session_rollback,
        super::db_session::op_db_session_close,
        super::db_session::op_db_session_touch,
        super::db_session::op_db_session_close_all,
        super::db_session::op_db_session_list,
        super::db_session::op_db_session_info,
        super::db_session::op_db_session_stats,
        super::blob::op_blob_put,
        super::blob::op_blob_get,
        super::blob::op_blob_del,
        super::blob::op_blob_url,
        super::blob::op_blob_upload_url,
        super::blob::op_blob_content_type,
        super::blob::op_blob_copy,
        super::blob::op_blob_move,
        super::blob::op_blob_read_range,
        super::blob::op_blob_put_stream_open,
        super::blob::op_blob_put_stream_chunk,
        super::blob::op_blob_put_stream_finish,
        super::blob::op_blob_put_stream_abort,
        super::blob_dynamic::op_blob_register,
        super::blob_dynamic::op_blob_unregister,
        super::blob_dynamic::op_blob_ping,
        super::blob_dynamic::op_blob_list_registered,
        super::blob_batch::op_blob_delete_batch,
        super::blob_batch::op_blob_copy_batch,
        super::blob_batch::op_blob_move_batch,
        super::blob::op_blob_upload_part_url,
        super::blob::op_blob_multipart_parts,
        super::blob::op_blob_multipart_complete,
        super::blob::op_blob_multipart_abort,
        super::blob::op_blob_upload_limits,
        super::blob_meta::op_blob_list,
        super::blob_meta::op_blob_buckets,
        super::blob_meta::op_blob_bucket_info,
        super::blob_meta::op_blob_metadata,
        super::blob_meta::op_blob_versions,
        super::blob_meta::op_blob_url_ex,
        super::blob_meta::op_blob_url_capabilities,
        super::bus::op_bus_publish,
        super::bus::op_bus_publish_bin,
        super::bus::op_bus_subscribe,
        super::bus::op_bus_kind,
        super::es::op_es_search,
        super::es::op_es_index,
        super::es::op_es_del,
        super::mail::op_mail_send,
        super::mail::op_mail_send_sync,
        super::mail::op_mail_enqueue,
        super::mail::op_mail_send_raw,
        super::mail::op_mail_result,
        super::mail::op_mail_profiles,
        super::plugins_op::op_plugins,
        super::plugins_op::op_oj_info,
        super::vars::op_vars_get,
        super::log::op_log,
        super::log::op_log_enabled,
        super::module_loader::op_resolve_cjs,
        super::oidc::op_oidc_sign,
        super::oidc::op_oidc_verify,
        super::oidc::op_oidc_info,
        super::sso::op_sso_providers,
        super::ws::op_ws_send,
        super::ws::op_ws_send_bin,
        super::cert::op_cert_gen,
        super::cert::op_cert_renew,
        super::crypto::op_jwt_sign,
        super::crypto::op_jwt_verify,
        super::crypto::op_jwt_durations,
        super::crypto::op_bcrypt_hash,
        super::crypto::op_bcrypt_verify,
        super::crypto::op_sha256_hex,
        super::crypto::op_sha256_bytes,
        super::crypto::op_md5_hex,
        super::crypto::op_md5_bytes,
        super::crypto::op_ed25519_verify,
        super::crypto::op_random_hex,
        super::crypto::op_crypto_random,
        super::crypto::op_aes_gcm_encrypt,
        super::crypto::op_aes_gcm_decrypt,
        super::ws::op_ws_frame_close,
        super::ws::op_ws_sess_set,
        super::ws::op_ws_join,
        super::ws::op_ws_leave,
        super::ws::op_ws_broadcast,
        super::ws::op_ws_broadcast_bin,
        super::ws::op_ws_relay_publish,
        super::ws::op_ws_relay_publish_bin,
        super::ws::op_ws_bin_set,
        super::ws::op_ws_bin_get,
        super::ws::op_ws_room_state_set,
        super::ws::op_ws_room_state_get,
        super::ws::op_ws_room_state_del,
        super::ws::op_ws_room_size,
        super::mq::op_mq_has,
        super::mq::op_mq_call,
        super::mq::op_tasks_stopping,
        super::mq::op_tasks_sleep,
        super::ldap::op_ldap_call,
        super::generic_axis::op_axis_call,
        super::predict::op_predict_run,
        super::predict::op_predict_cancel,
        super::vector::op_vector_create_collection,
        super::vector::op_vector_upsert,
        super::vector::op_vector_search,
        super::vector::op_vector_migrate,
        super::vector::op_vector_progress,
        super::job_lease::op_jobs_acquire,
        super::job_lease::op_jobs_check,
        super::job_lease::op_jobs_renew,
        super::job_lease::op_jobs_release,
        super::job_lease::op_jobs_audit,
        super::job_lease::op_jobs_audit_query,
        super::fs::op_fs_resolve,
        super::exec::op_exec_run,
        super::exec::op_exec_spawn,
        super::exec::op_exec_read,
        super::exec::op_exec_kill,
        super::exec::op_exec_exit,
        super::yaml::op_yaml_parse,
        super::yaml::op_yaml_stringify,
        super::reload_bridge::op_server_reload_config,
        super::dispatch_bridge::op_dispatch,
        super::dispatch_bridge::op_dispatch_on_internal,
        super::work_pool::op_work_new,
        super::work_pool::op_work_post,
        super::work_pool::op_work_recv,
        super::work_pool::op_work_terminate,
        super::work_pool::op_worker_msg_take,
        super::work_pool::op_work_reply,
        super::work_pool::op_work_done_boundary,
        super::cdp::op_chrome_navigate,
        super::cdp::op_chrome_evaluate,
        super::cdp::op_chrome_print_pdf,
        super::cdp::op_chrome_screenshot,
        super::cdp::op_chrome_set_viewport,
        super::cdp::op_chrome_set_script_disabled,
        super::node_compat::op_nc_digest,
        super::node_compat::op_nc_hmac,
        super::node_compat::op_nc_pbkdf2,
        super::node_compat::op_nc_cipher,
        super::node_compat::op_nc_zlib,
    ],
    esm_entry_point = "ext:bridge_ext/bootstrap.js",
    options = { stable: Arc<StableState> },
    state = |state, options| {
        state.put(options.stable.clone());
        // 创建即钉创建代快照（v0.1.122）：oj exec / oj test 等裸 runtime 路径不经
        // checkout_reset，db/守卫 op 仍需读到本代装配；池路径每请求 checkout_reset
        // 重钉（reset 清 None 后按参 Some），不受此初值影响。
        state.put(ReqState {
            assembly: Some(options.stable.assembly_snapshot()),
            ..Default::default()
        });
        // deno_websocket 的 op_ws_check_permission_and_cancel_handle 要求 OpState
        // 里有 PermissionsContainer——出站 WS 与 fetch 同一信任边界。
        // 放在 bridge_ext 的 state 闭包：HTTP 池 / 任务 / `oj test` 三路径统一生效。
        // fs 轴（v0.1.53）：net 等轴恒放行（出站行为不变），read/write 收窄到
        // config `fs:` 段的 jail（未配置 = 双 deny，PermissionDenied）。
        state.put(super::fs::container_for(options.stable.fs.as_deref()));
        // worker plane 的 JS 句柄表（per-runtime，v0.1.149 P0）：`new Worker` 分配
        // js_handle → post/recv/terminate 按它路由 worker_id。RefCell：相关 op 均
        // 同步完成（async op 只在借出后持 Arc future），池 runtime 是 !Send 的。
        state.put(std::cell::RefCell::new(super::work_pool::WorkerHandles::default()));
    },
);
