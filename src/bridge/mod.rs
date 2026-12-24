//! bridge：注入到 deno_core JsRuntime 的 JS SDK 全局对象（JS 全局由 bootstrap.js 装配）。
//! 按绑定类型分文件组织：
//!   - json.rs     —— json.ok/fail/header 统一信封与返回头
//!   - db.rs       —— db.query/exec 与 DB(name) 命名实例（异步 op，支持绑定参数）
//!   - query.rs    —— 安全查询构造器（sea-query + SchemaRegistry 白名单，参数化值）
//!   - fetch       —— fetch 全局 = deno_fetch 扩展（WHATWG，见 ws_client_extensions）
//!   - http.rs     —— http.* 请求上下文（只读，懒加载）
//!   - kv.rs       —— redis 内存 KV 抽象（get/set，无 Redis 时联调用）
//!   - log.rs      —— log.debug/info/warn/error 结构化日志（tracing）
//!   - envelope.rs —— {code,msg,data} 统一信封
//!   - registry.rs —— SchemaRegistry 表/列白名单（SQL 注入根治点）
//!   - runtime.rs  —— RuntimePool：复用 JsRuntime（预热 = 快照等价），V8 代码缓存
//!   - loader.rs   —— HandlerStore：handler 源码加载 + 热重载（FS / 嵌入）
//!   - transpile.rs—— TS→JS 转译（deno_ast strip types）+ mtime 全局缓存
//!   - inspector.rs—— InspectorServer：deno_core 自带 inspector 的 DevTools WS 桥
//!   - bootstrap.js —— JS 侧全局对象装配
//!
//! 状态拆分（revised）：
//! - `StableState`：跨请求不变（kv / dbs / client / registry / loader），`Arc` 共享，创建一次。
//! - `ReqState`：每请求可变（req / 响应捕获 / done），存入 OpState，checkout 时重置。
//!
//! 如此 JsRuntime 可池化复用而不串号请求。

mod accessor_sqlx;
pub mod audit;
pub mod auth;
pub mod blob;
pub mod blob_batch;
pub mod blob_dynamic;
pub mod blob_meta;
pub mod broker;
mod bus;
pub mod bus_backend;
pub mod cdp;
pub mod cert;
pub mod client_db;
mod crypto;
mod db;
pub mod db_backend;
pub mod db_ddl;
pub mod db_error;
pub mod db_exec;
mod db_explain;
pub mod db_export;
pub mod db_import;
mod db_introspect;
pub mod db_policy;
mod db_query;
pub mod db_quota;
mod db_seq;
pub mod db_session;
mod db_stream;
mod db_tx;
pub mod dialect_caps;
pub mod dispatch_bridge;
mod embedded_js;
mod envelope;
mod es;
pub mod exec;
pub(crate) mod ffi;
pub mod frame_pool;
pub mod fs;
pub mod generic_axis;
pub mod guard;
pub mod handle_core;
mod http;
pub mod import_scan;
mod inspector;
mod introspect;
pub mod job_lease;
mod jsnum;
mod json;
mod kv;
pub mod ldap;
mod loader;
mod log;
pub mod mail;
pub mod mgmt;
mod module_loader;
pub mod module_scan;
pub mod mq;
mod named_registry;
pub mod node_compat;
pub mod oidc;
mod placeholder;
pub mod platform;
pub mod plugin_loader;
mod plugins_op;
pub mod predict;
mod query;
mod registry;
pub mod relay;
pub mod reload_bridge;
mod runtime;
pub mod secret_axis;
pub mod sql_trace;
pub mod sso;
mod stream;
pub mod task_pool;
pub mod transpile;
mod vars;
pub mod vector;
pub mod work_pool;
mod ws;
mod yaml;

pub use accessor_sqlx::SqlxAccessor;
pub use auth::AuthGuard;
pub use blob::{BlobBackend, BlobServed, LocalBlob, valid_key};
pub use bus::{Bus, BusPayload, EventBroker};
pub use bus_backend::{BusBackend, BusBackendRegistry};
pub use client_db::{ClientDbEntry, ClientDbRegistry};
pub use crypto::JwtCfg;
pub use db::{DataAccessor, Dialect, InMemoryAccessor, Row};
pub use db_backend::{DbBackend, DbBackendRegistry};
pub use embedded_js::patch_fs_loaded_sources;
pub use envelope::{fail, ok, status_code};
pub use es::EsBackend;
pub use http::{RequestInfo, UploadedFile};
pub use kv::{InMemoryKV, KVStore};
pub use ldap::{FfiLdapBackend, LdapBackend, LdapConfig};
pub use loader::HandlerStore;
// resolve_relative / resolve_alias 一并导出：oj build 的导入实化用**同一份探针**，
// 使 dev 与 release 对同一 specifier 命中同一文件（dev 能跑 release 炸的一类缺陷）。
pub use module_loader::{
    LoaderShared, OjModuleLoader, resolve_alias, resolve_relative, strip_verbatim,
    versioned_specifier,
};
// 模块索引：源码树 → 模块根 → 模块名 / URL 前缀。运行期（别名解析）与构建期（导入实化、
// 路由、检查）共用同一份发现结果，避免「dev 认、build 不认」的分叉。
pub use module_scan::{
    ModuleEntry, ModuleIndex, manifest_head, resolve_prefix, resolve_roots, stray_manifests,
    validate_module, validate_prefix, validate_version,
};
pub use mq::MqInstance;
pub use named_registry::NamedRegistry;
pub use plugin_loader::PluginInfo;
/// 构造器 LIMIT 配置（`db_query:` 段；v0.1.20）——config 与装配层都要用。
pub use query::QueryLimits;
pub use registry::{ColumnType, SchemaRegistry};
// boot_runtime / spawn_runtime 供池外入口（oj test 运行时 / worker 线程）复用。
pub use runtime::{
    BOOT_TIMEOUT, boot_runtime, heap_create_params, heap_guard_fired, install_heap_limit_callback,
    spawn_runtime,
};

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use deno_core::{OpState, PollEventLoopOptions, op2};

/// 契约实现（DataAccessor/KVStore）的统一错误返回（stdlib，不泄漏 deno 类型）。
pub type BridgeResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

mod run_chain;
mod sessions;
mod state;

pub use sessions::*;
pub use state::*;

/// bridge_ext 的 ESM 源（编译期内嵌）。
///
/// **不**用 `esm = [dir "src/bridge", "bootstrap.js"]`：deno_core 0.411 的 `dir` 形式会
/// 把 `concat!(CARGO_MANIFEST_DIR, ...)` 的**构建机绝对路径**编进二进制，且产出
/// `LoadedFromFsDuringSnapshot`；未启用 startup snapshot 时运行期按该路径读盘，在非
/// 构建机上必然 ENOENT（"Failed to initialize a JsRuntime"）。内嵌后与机器无关。
const BRIDGE_ESM: &[deno_core::ExtensionFileSource] = &[deno_core::ExtensionFileSource::new(
    "ext:bridge_ext/bootstrap.js",
    deno_core::ascii_str_include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/bridge/bootstrap.js"
    )),
)];

/// bridge_ext 懒加载 ESM（v0.1.143，`sql.parse`）：vendored node-sql-parser 5.4.0
/// bundle 约 2.5MB + 契约实现 sql_parse_impl.js，禁止静态进 bootstrap.js 的 ESM 图
/// （每个池化 runtime 都要解析一遍，吃掉冷启动优化）。注册为
/// `lazy_loaded_esm_files`，首次 `sql.parse` 经 `core.createLazyLoader`
/// （op_lazy_load_esm，同步装载+求值、loader 自带 memo）拉取。
/// vendor 走 `Computed`（`LazyLock` 内 `include_str!` → `Arc<str>`，进程内一次拷贝）
/// 而非 `ascii_str_include!` 常量：2.5MB 的 const-eval 会触发 rustc 的
/// `long_running_const_eval`（该 lint 对 `#[allow]` 不生效，rustc#125290），
/// 编译期白扫一遍 2.5MB 也不值得。ASCII 门禁由 mod_tests 的 7-bit 守卫承担。
/// 小文件（impl 门面）仍走 `ascii_str_include!` 零拷贝常量。运行期零读盘，无需 patch。
/// 注意 `core.loadExtScript` 是 classic-script 通道，看不到 lazy ESM。
static BRIDGE_LAZY_ESM: std::sync::LazyLock<Vec<deno_core::ExtensionFileSource>> =
    std::sync::LazyLock::new(|| {
        vec![
            deno_core::ExtensionFileSource::new(
                "ext:bridge_ext/sql_parse_impl.js",
                deno_core::ascii_str_include!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/src/bridge/sql_parse_impl.js"
                )),
            ),
            deno_core::ExtensionFileSource::new_computed(
                "ext:bridge_ext/vendor_sql_parser.js",
                std::sync::Arc::from(include_str!("vendor_sql_parser.js")),
            ),
            // node:buffer/crypto/zlib shim（v0.1.150 P1a）：Buffer 承载 = vendored
            // feross/buffer 6.0.3（同上 Computed 形态；约 70KB 未到 const-eval 量级，
            // 但与 2.5MB vendor 同形态归置）；crypto/zlib 承诺面骨架 + Buffer 门面
            // 走 ascii_str_include! 零拷贝常量。消费通道 = core.createLazyLoader
            // （spec：ext:bridge_ext/shims/<name>.js，T3 的 op 接线依赖这四个逐字
            // specifier）；门面经静态 ext: import 拉 vendor（sql_parse_impl 先例）。
            deno_core::ExtensionFileSource::new_computed(
                "ext:bridge_ext/shims/vendor_buffer.js",
                std::sync::Arc::from(include_str!("shims/vendor_buffer.js")),
            ),
            deno_core::ExtensionFileSource::new(
                "ext:bridge_ext/shims/node_buffer_impl.js",
                deno_core::ascii_str_include!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/src/bridge/shims/node_buffer_impl.js"
                )),
            ),
            deno_core::ExtensionFileSource::new(
                "ext:bridge_ext/shims/node_crypto_impl.js",
                deno_core::ascii_str_include!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/src/bridge/shims/node_crypto_impl.js"
                )),
            ),
            deno_core::ExtensionFileSource::new(
                "ext:bridge_ext/shims/node_zlib_impl.js",
                deno_core::ascii_str_include!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/src/bridge/shims/node_zlib_impl.js"
                )),
            ),
            // blob chunk 通道 helper（REQ-U5，v0.1.151 P2）：readChunks/writeChunks
            // 循环体（readRange / putStream* 之上的 lazy 面）。小文件走
            // ascii_str_include! 零拷贝常量——非 ASCII 编译期即 fail。消费通道 =
            // core.createLazyLoader（sql_parse_impl 先例）。
            deno_core::ExtensionFileSource::new(
                "ext:bridge_ext/blob_chunks_impl.js",
                deno_core::ascii_str_include!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/src/bridge/blob_chunks_impl.js"
                )),
            ),
        ]
    });

/// 构造 `bridge_ext`（bootstrap.js 编进二进制）。所有运行入口都应经此函数取扩展。
pub fn bridge_ext_init(stable: Arc<StableState>) -> deno_core::Extension {
    let mut ext = bridge_ext::init(stable);
    ext.esm_files = std::borrow::Cow::Borrowed(BRIDGE_ESM);
    ext.lazy_loaded_esm_files = std::borrow::Cow::Borrowed(BRIDGE_LAZY_ESM.as_slice());
    ext
}

/// 出站网络扩展面（v0.1.8，spec 2026-09-08）：deno_fetch 提供 WHATWG `fetch`
/// 全局（bootstrap.js 从 ext:deno_fetch/26_fetch.js 导出挂载），deno_websocket
/// 提供 WHATWG `WebSocket`；两者 JS 经 core.loadExtScript 依赖 deno_web /
/// deno_webidl / deno_net 的扩展 JS，故五个扩展一并注册、顺序即依赖序。
/// https fetch 与 wss 握手共用 FetchOptions 的根证书（op_ws_create 从 OpState
/// 读取）——webpki-roots（Mozilla 根集）编译进二进制，零系统依赖。
pub fn ws_client_extensions() -> Vec<deno_core::Extension> {
    // 全图 rustls 只启用 aws_lc_rs（deno_tls、hyper-rustls 的 aws-lc-rs、reqwest 的
    // __rustls-aws-lc-rs），**无 ring**；但 provider 是进程级单例，显式钉死 aws_lc_rs
    // 才能消除「谁先建 ClientConfig 谁定 provider」的竞态（default 未装时 rustls 拒绝
    // 自动判定，ClientConfig::builder() 直接 panic）。oj-mail 插件同样装 aws_lc_rs，
    // 两处落在同一实例上。
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let roots: Arc<dyn deno_tls::RootCertStoreProvider> =
        Arc::new(StaticRoots(deno_tls::create_default_root_cert_store()));
    vec![
        deno_webidl::deno_webidl::init(),
        deno_web::deno_web::init(
            Arc::new(deno_web::BlobStore::default()),
            None,  // maybe_location
            false, // enable_css_parser_features
            deno_web::InMemoryBroadcastChannel::default(),
        ),
        deno_fetch::deno_fetch::init(deno_fetch::Options {
            root_cert_store_provider: Some(roots),
            ..Default::default()
        }),
        deno_net::deno_net::init(None, None),
        deno_websocket::deno_websocket::init(),
        // fs 轴（v0.1.53）：deno_fs 依赖 deno_io 的 read/write 原语（30_fs.js 经
        // loadExtScript 引 ext:deno_io/12_io.js），两扩展一并注册、顺序即依赖序。
        // FileSystemRc 在无 sync feature 时是 Rc（非 Arc），故 Rc::new(RealFs)。
        deno_io::deno_io::init(Some(deno_io::Stdio::default())),
        deno_fs::deno_fs::init(std::rc::Rc::new(deno_fs::RealFs)),
    ]
}

/// webpki-roots 根集的静态 provider（trait 只要求返回同一份引用）。
struct StaticRoots(deno_tls::rustls::RootCertStore);

impl deno_tls::RootCertStoreProvider for StaticRoots {
    fn get_or_try_init(&self) -> Result<&deno_tls::rustls::RootCertStore, deno_error::JsErrorBox> {
        Ok(&self.0)
    }
}

/// 任务驱动出口（spec §6）：Stopped = flag 置位后自然收场；Crashed = 顶层抛错/加载失败
/// （监督重启信号）；Killed = grace 到期强杀（terminate + event loop 兜底，SIGSEGV 纪律）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskExit {
    Stopped,
    Crashed(String),
    Killed,
}

impl Bridge {
    /// 任务常驻驱动（spec §6，评审 F3+F5）：任务文件**一律按 ESM side-module 加载**
    ///（不走 looks_cjs 启发式——无 import/export 的任务文件、release minify 后无空格的
    /// import 都会被它误伤），先 mod_evaluate 再驱动 event loop；不武装 handler 超时。
    /// flag 置位 → 任务循环检测退出（TLA 自然完成）；grace 到期仍不退 → 看门狗线程
    /// 跨线程 terminate_execution（紧 JS 循环会饿死本线程的协作式 select，只能靠它）
    /// → 再兜一轮 event loop → 丢弃 runtime（不归还池）。
    /// CJS 写法（require/module.exports）在 ESM 语义下自然 ReferenceError → Crashed。
    pub async fn run_task(
        &self,
        path: &std::path::Path,
        flag: Arc<AtomicBool>,
        grace: std::time::Duration,
    ) -> TaskExit {
        let src = match transpile::cached_transpile(path) {
            Ok(s) => s,
            Err(e) => return TaskExit::Crashed(format!("task compile: {e}")),
        };
        // 入口不经 module loader（评审 F3：TS 转译会吞掉空 `export {}`，loader 的
        // looks_cjs 会把入口误包成 CJS 绞杀 TLA）——直接以转译源 + 任务文件自身的
        // versioned URL 走 side-module：TLA 保真，相对导入以任务目录解析，共享库照常。
        let spec = match module_loader::versioned_specifier(path) {
            Ok(s) => s,
            Err(e) => return TaskExit::Crashed(format!("task spec: {e}")),
        };
        let mut rt = match self
            .checkout_reset(
                RequestInfo::default(),
                None,
                &self.pool.stable().assembly_snapshot(),
            )
            .await
        {
            Ok(rt) => rt,
            Err(e) => return TaskExit::Crashed(e.to_string()),
        };
        // worker plane 锚点（v0.1.150 P1a T5）：任务无模块上下文 → `new Worker` 的
        // base_dir = 任务文件自身目录（spec 相对任务文件解析，与相对 import 同锚）。
        {
            let st = rt.op_state();
            st.borrow_mut().borrow_mut::<ReqState>().base_dir =
                path.parent().map(|p| p.to_path_buf());
        }
        let id = match rt
            .load_side_es_module_from_code(&spec, format!("{src}\n"))
            .await
        {
            Ok(id) => id,
            Err(e) => return TaskExit::Crashed(e.to_string()),
        };
        // 先武装看门狗再 mod_evaluate：TLA 紧循环（如 `while(true){ await poll() }`
        // 且 op 同步就绪）会把 mod_evaluate 的初始 microtask checkpoint 饿死到永不
        // 返回——宿主线程连 select 的协作分支都轮不到，停机 flag 只能由看门狗代盯，
        // grace 到点由它跨线程 terminate（SIGSEGV 纪律：terminate 后本线程兜一轮
        // event loop 再丢弃，绝不归还池）。
        let handle = rt.v8_isolate().thread_safe_handle();
        self.kill.arm_on_flag(handle, flag, grace);
        let eval = rt.mod_evaluate(id);
        // terminate 落在 isolate「未执行 JS」的窗口会被 V8 锁存，TLA promise 被
        // 悬空——eval 可能永不 settle。故除自然驱动外，还需盯 fired：一旦看门狗
        // 熔断即放弃等待，按 Killed 收场。
        let natural = tokio::select! {
            r = async {
                let looped = rt.run_event_loop(PollEventLoopOptions::default()).await;
                let evaled = eval.await;
                looped.and(evaled)
            } => Some(r),
            _ = async {
                while !self.kill.fired() {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            } => None,
        };
        let fired = self.kill.disarm();
        match natural {
            // 熔断后的兜底轮加超时：被终止的 isolate 不保证 event loop 还能返回；
            // 超时即放弃（runtime 反正要丢弃，绝不归还池——SIGSEGV 纪律）。
            _ if fired => {
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(1),
                    rt.run_event_loop(PollEventLoopOptions::default()),
                )
                .await;
                TaskExit::Killed
            }
            Some(Err(e)) => {
                let _ = rt.run_event_loop(PollEventLoopOptions::default()).await;
                TaskExit::Crashed(e.to_string())
            }
            Some(Ok(())) => {
                let _ = rt.run_event_loop(PollEventLoopOptions::default()).await;
                TaskExit::Stopped
            }
            None => unreachable!("fired implies the fired-watch arm above"),
        }
    }
}

/// finish()：标记会话完成。
#[op2(fast)]
fn op_finish(state: &mut OpState) {
    state.borrow_mut::<ReqState>().done = true;
}

/// 模块 driver 的异常回传（perf F2）：bootstrap 的 `__ojRun` catch 后存入 ReqState，
/// run_side_driver 据此映射 RunError::Core（isolate 丢弃语义与旧 module 路径一致）。
#[op2(fast)]
fn op_driver_error(state: &mut OpState, #[string] msg: &str) {
    state.borrow_mut::<ReqState>().driver_error = Some(msg.to_string());
}

/// 响应捕获（json.ok/fail 写入，server 层读取后写回 HTTP 响应）。
///
/// 流式响应（v0.1.35）：若 handler 调用 `json.stream()`/`json.sse()`，`stream` 为 Some，
/// `server` 用 `axum::body::Body::from_stream` 写出，`body` 字段被忽略（流式路径绕过信封）。
/// 非流式：走 `body`（与历史行为一致，所有存量调用点无需改动）。
#[derive(Default, Debug)]
pub struct Capture {
    pub status: u16,
    /// 响应头（有序、可重名；Set-Cookie 依赖多值同存，json.header 追加写入）。
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub stream: Option<tokio::sync::mpsc::UnboundedReceiver<bytes::Bytes>>,
    /// `json.raw` 产物（无统一信封；MCP/JSON-RPC 信封检测豁免依据，ReqState.raw 镜像）。
    pub raw: bool,
}

impl Capture {
    /// 按名取**最后一个**值（与旧 HashMap 覆盖写语义一致：同名后写覆盖先写的读取结果）。
    /// 大小写敏感（HTTP 头名语义本大小写不敏感，旧实现即敏感，保持不变）。
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .rev()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// Bridge：持有 runtime 池、handler 仓库，并执行 handler 脚本。
/// （StableState 由 pool 构造期捕获，经 OpState 注入；此处不另持 Arc。）
pub struct Bridge {
    pool: runtime::RuntimePool,
    handlers: HandlerStore,
    /// 是否启用 inspector（透传至 runtime 工厂）。
    inspect: bool,
    /// 超时熔断（每 Bridge 一个看门狗线程）。
    kill: Arc<runtime::KillSwitch>,
}

#[cfg(test)]
#[path = "mod_tests.rs"]
#[allow(clippy::await_holding_lock)]
mod tests;

#[cfg(test)]
#[path = "compaction_reader_tests.rs"]
mod compaction_reader_tests;

#[cfg(test)]
#[path = "sql_parse_tests.rs"]
mod sql_parse_tests;

#[cfg(test)]
#[path = "predict_tests.rs"]
mod predict_tests;

#[cfg(test)]
#[path = "vector_tests.rs"]
mod vector_tests;

#[cfg(all(test, unix))]
#[path = "cdp_fake_tests.rs"]
mod cdp_fake_tests;

#[cfg(test)]
#[path = "blob_gateway_tests.rs"]
mod blob_gateway_tests;

#[cfg(test)]
#[path = "db_gateway_tests.rs"]
mod db_gateway_tests;

#[cfg(test)]
#[path = "vector_predict_gateway_tests.rs"]
mod vector_predict_gateway_tests;

#[cfg(test)]
#[path = "ffi_blob_tests.rs"]
mod ffi_blob_tests;

#[cfg(test)]
#[path = "ws_gateway_tests.rs"]
mod ws_gateway_tests;

#[cfg(test)]
#[path = "blob_meta_op_tests.rs"]
mod blob_meta_op_tests;
#[cfg(test)]
#[path = "db_seq_gateway_tests.rs"]
mod db_seq_gateway_tests;
#[cfg(test)]
#[path = "ffi_pure_tests.rs"]
mod ffi_pure_tests;
#[cfg(test)]
#[path = "mgmt_gateway_tests.rs"]
mod mgmt_gateway_tests;
#[cfg(test)]
#[path = "policy_guard_crypto_tests.rs"]
mod policy_guard_crypto_tests;

#[cfg(test)]
#[path = "task_pool_lifecycle_tests.rs"]
mod task_pool_lifecycle_tests;

#[cfg(test)]
#[path = "db_catalog_gateway_tests.rs"]
mod db_catalog_gateway_tests;

#[cfg(test)]
#[path = "jobs_gateway_tests.rs"]
mod jobs_gateway_tests;

#[cfg(test)]
#[path = "dbx_ops_extra_tests.rs"]
mod dbx_ops_extra_tests;

#[cfg(test)]
#[path = "dbx_cov17_tests.rs"]
mod dbx_cov17_tests;
