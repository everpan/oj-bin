//! 进程内应用装配：`App` 抽取自原 `serve_cmd::start` 的装配段。
//!
//! 设计要点（评审修正清单）：
//! - 单一 `StableState` 在 `from_config` 内构造一次，被 `App` 的 actor 工厂与测试运行时
//!   共享（同一组 `bus`/`dbs`/`kv`/`loader`/`es` Arc），保证 in-memory 后端跨家族互通（修正 #2）。
//! - `dispatch` 以 `axum::Router::oneshot` 在进程内跑完整路由 + 真实运行时 + 真实后端，
//!   零 TCP（对标 Go Fiber `app.Test`）。WS upgrade 经 oneshot 返回 101，由 `op_client_dispatch`
//!   占位处理，不跑帧循环（修正 #3）。
//! - 外层 `timeout` 包裹防止 handler 死循环挂死测试 task（修正 #10）。

#![allow(clippy::needless_borrow)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::Request;
use only_js::bridge::Bridge;
use only_js::bridge::{EventBroker, PerGenAssembly, StableState};
use only_js::contract::InputContractRegistry;

/// 进程内 HTTP 派发契约：测试运行时把 `Arc<App>` 注入 OpState，JS `client` 全局经
/// `op_client_dispatch` 调它。trait 必须 `Send+Sync+'static` 且方法用 `async_trait`
/// （不能用 `-> impl Future`，否则非对象安全，`Arc<dyn>` 编不过——修正 #6）。
#[async_trait]
pub trait ClientTransport: Send + Sync + 'static {
    /// 派发一个已构造好的请求，返回完整响应（含 101 upgrade）。
    async fn dispatch(&self, req: Request<Body>) -> axum::http::Response<Body>;
    /// API 基础前缀（如 `/v1/api`）；op 拼进 path，测试写 `client.get("/x")` 即可（修正 #7）。
    fn base(&self) -> &str;
}

/// 共享运行时：装配产物 + 进程内 dispatch 句柄。
pub struct App {
    router: Router,
    #[allow(dead_code)]
    bus: Arc<dyn EventBroker>,
    /// 与 actor 工厂共享同一组后端的 StableState，供测试运行时（bridge_ext）复用（修正 #2）。
    stable: Arc<StableState>,
    /// 后端装配产物（含所有后端连接池 + 插件 vtable）。热更时复用以避免重连（§5 ②）。
    backend: Arc<Backend>,
    base: String,
    /// 长任务停机 flag（spec §6）：信号处理器置位，任务 Bridge 经 Extras 注入。
    tasks_flag: Arc<std::sync::atomic::AtomicBool>,
    /// 任务 Bridge 工厂（tasks_flag = Some(flag)；与 actor 工厂共享全部后端 Arc）。
    make_task_bridge: Arc<dyn Fn() -> Bridge + Send + Sync>,
    /// 鉴权守卫句柄（任务管理 API 复用同一守卫，PRD v2 FR-API-AUTH-001）。
    auth_guard: Option<Arc<dyn only_js::bridge::AuthGuard>>,
    /// 租户头配置（任务管理 API 同管线语义）。
    tenant_header: Option<String>,
    tenant_anon: Vec<String>,
    /// 影子装配产物（v0.1.122 D3，仅复用路径 Some）：新一代 PerGenAssembly，
    /// `do_reload` 在 commit 后经 `take_pending_assembly` 取走并换槽。
    pending_assembly: Option<PerGenAssembly>,
}

/// dispatch 外层超时（handler 死循环 KillSwitch 兜底 server.timeout，这里再兜底测试 task）。
const DISPATCH_TIMEOUT: Duration = Duration::from_secs(60);

/// 后端装配产物（spec §2.1）：`stable` 是唯一数据源——kv/dbs/registry/loader/blobs/bus/
/// es/modules/plugins/... 全在 StableState，Backend 不逐字段复制；auth_guard 与 Bridge
/// 工厂因不进 StableState 而单独持有。exec/test 的手工 runtime 与 server 的 App 共用
/// 同一份后端。
pub struct Backend {
    /// 唯一数据源：手工 `JsRuntime`（exec/test）经 `stable()` 注入（§2.1）。
    stable: Arc<StableState>,
    /// auth 守卫（oj-auth 插件 vtable 构造；cfg.auth 未配置 → None）。
    auth_guard: Option<Arc<dyn only_js::bridge::AuthGuard>>,
    /// Bridge 工厂。tasks_flag 参数化：None = HTTP 桥，Some = 任务桥。
    make_bridge_of: Arc<dyn Fn(Option<Arc<std::sync::atomic::AtomicBool>>) -> Bridge + Send + Sync>,
    /// 入参契约注册表（v0.1.44）。与 `StableState.input_contracts` **同一个 Arc**：
    /// 路由表建成后由装配写入一次，所有 Bridge（含已构造的）立即共享。
    input_contracts: Arc<std::sync::RwLock<InputContractRegistry>>,
}

impl Backend {
    /// StableState 单源访问器。
    pub fn stable(&self) -> &Arc<StableState> {
        &self.stable
    }
    /// auth 守卫句柄（HTTP 层 Pipeline / App 消费）。
    pub fn auth_guard(&self) -> Option<&Arc<dyn only_js::bridge::AuthGuard>> {
        self.auth_guard.as_ref()
    }
    /// HTTP 桥工厂（= make_bridge_of(None)）。
    pub fn make_bridge(&self) -> impl Fn() -> Bridge + Send + Sync {
        let f = self.make_bridge_of.clone();
        move || f(None)
    }
    /// 入参契约注册表句柄（装配后填充；回填给 ServerInputContract 用）。
    pub fn input_contracts(&self) -> &Arc<std::sync::RwLock<InputContractRegistry>> {
        &self.input_contracts
    }
    /// 任务桥工厂（tasks_flag = Some(flag)；停机 flag 由 HTTP 层创建并传入）。
    pub fn make_task_bridge(
        &self,
        flag: Arc<std::sync::atomic::AtomicBool>,
    ) -> Arc<dyn Fn() -> Bridge + Send + Sync> {
        let f = self.make_bridge_of.clone();
        Arc::new(move || f(Some(flag.clone())))
    }

    /// 换代（v0.1.122 D3）：单指针换槽，全 Bridge 下一请求起读新代；
    /// do_reload 在 commit 返回后调用（失败路径零指针移动）。
    pub fn swap_assembly(&self, next: PerGenAssembly) {
        self.stable.swap_assembly(next);
    }
}

/// 后端装配（spec §2.2 归属表 #1-#20 + #23）：redis warn → loader → ext_boot → 插件 →
/// kv/es/blob → dbs+db_override → query_limits → ownership/sql_guard → schema+modules →
/// auth/jwt/oidc → bus → mail（显式 install deliver 路由）→ ldap → mq → vars →
/// StableState 组装 + Bridge 工厂。23 步的顺序即语义在后段内部保持原相对顺序；
/// HTTP 步（证书门禁/匿名路径校验/迁移 gate 执行/seed/fixtures/ext_boot 预热/路由表）
/// 留在 `App::from_config`——exec/test 手工 runtime 经此拿到与 server 同一份后端
/// （无证书门禁，故可在无证书 config 上构造）。
///
/// 各资源根 key 的默认 profile 选择（对应 `oj test`/`oj exec` 的 `--db`/`--redis`/`--blob`/
/// `--es`/`--broker`/`--kafka`/`--rabbit`）。None → 字面 "default"；给定 profile 在 config 段中
/// 不存在 → 装配期 fail-fast。`db` 在请求期做字面 "default" 重定向；其余轴在装配期把选中
/// profile 烘焙为 "default" 别名（或选为唯一活跃实例）。
#[derive(Default, Clone)]
pub struct ResourceProfiles {
    pub db: Option<String>,
    pub redis: Option<String>,
    pub blob: Option<String>,
    pub es: Option<String>,
    pub broker: Option<String>,
    pub kafka: Option<String>,
    pub rabbit: Option<String>,
}

#[async_trait]
impl ClientTransport for App {
    async fn dispatch(&self, req: Request<Body>) -> axum::http::Response<Body> {
        App::dispatch(self, req).await
    }
    fn base(&self) -> &str {
        App::base(self)
    }
}

mod assemble;
mod gates;
mod legacy_view;
mod mounts;
mod worker_init;

// 以下 glob 的使用者主要是 tests 的 `use super::*`（rustc unused 分析不追
// glob 链，故显式 allow）；lib 侧经类型/函数路径直呼，不依赖 glob。
#[allow(unused_imports)]
pub(crate) use assemble::*;
pub use assemble::{
    assemble_backend, build_ldap_backend, build_mail_backend, drain_mail_backend, ext_boot_spec,
};
#[allow(unused_imports)]
pub(crate) use gates::*;
#[allow(unused_imports)]
pub(crate) use legacy_view::*;
#[allow(unused_imports)]
pub(crate) use mounts::*;
#[allow(unused_imports)]
pub(crate) use worker_init::*;

#[cfg(test)]
#[path = "app_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "app_assembly_tests.rs"]
mod app_assembly_tests;
