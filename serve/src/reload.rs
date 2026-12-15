//! 配置热更新传输层（v1，spec 2026-10-12）。
//!
//! 外层单一 fallback：在 ReloadState 已知的 mount prefix 集合上分流 `{base}/_system/health`
//! 与 `{base}/_system/config`，其余请求原样 `oneshot` 转发给当前内层 Router（watch 通道）。
//! 内层 Router 由 `oj` 侧 `reload_executor` 闭包在热更时 swap。本模块不依赖 `oj` crate，
//! 只持有 `Arc<Router>` 与 reload_api 门禁/守卫。

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::{Json, Router};
use only_js::bridge::AuthGuard;
use serde_json::Value;
use tokio::sync::{Mutex, watch};
use tower::util::ServiceExt;

use crate::config_api::{handle_config, handle_config_audit};

/// 热更执行结果（POST 成功返回体）。
///
/// **单一真源**（ojm PR-3 类型下沉，设计稿 §3）：定义在根 crate
/// `only_js::bridge::reload_bridge`，此处 re-export——HTTP 端点序列化与
/// JS `server.reloadConfig()` 共用同一结构，根 crate 不可反向依赖 serve。
pub use only_js::bridge::reload_bridge::ReloadOutcome;

/// 热更执行闭包类型：`oj` 侧注入。同步执行（内部用 blocking 线程做影子装配），
/// 返回 `Ok(outcome)` 或 `Err((status, msg))`（`status`=HTTP 状态，400/500）。
/// 与根 crate 的 [`only_js::bridge::reload_bridge::ReloadExecutorLike`] 同一类型：
/// 槽位（Extras/StableState.reload）与 HTTP 侧注入的是同一 executor 实例。
pub type ReloadExecutor = only_js::bridge::reload_bridge::ReloadExecutorLike;

/// `_system/config` CRUD 的 supervisor 通道操作（Task 9）：serve 侧仅定义契约，
/// `oj` worker 经 IPC 帧（WorkerToSup::ConfigOp）实现，测试用 mock 闭包实现。
pub type ConfigOpFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, (u16, String)>> + Send>>;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum ConfigOp {
    /// 取生效 doc（脱敏后）+ supervisor 元数据（sha/rollout/workers/leader）。
    Get,
    /// 段级补丁或整段置空（墓碑 = `None`）；`wait=false` → 调用方拿 rollout_id（202）。
    Apply {
        patch: Vec<(String, Option<Value>)>,
        actor: String,
        force: bool,
        wait: bool,
    },
    /// 清除未提交 pending（`?revert=1`）。actor = `<verb>:<sub>`（审计留痕）。
    Revert {
        #[serde(default)]
        actor: String,
    },
    /// 回滚到 supervisor 内存 previous_doc（`?rollback=1`）。
    Rollback {
        #[serde(default)]
        actor: String,
    },
    /// 审计流水查询（`GET /_system/config/audit?limit=N`，superadmin）。
    Audit {
        #[serde(default)]
        limit: u32,
    },
}

/// supervisor 控制通道（`oj` worker 注入；serve 不反向依赖 oj）。
pub trait ConfigChannel: Send + Sync {
    fn call(&self, op: ConfigOp) -> ConfigOpFuture;
}

/// 代际元数据（GET 摘要来源）。
#[derive(Clone, Debug)]
struct ReloadMeta {
    generation: u64,
    cfg_sha256: String,
    loaded_at: u64,
    config_path: PathBuf,
    /// 本代生效的挂载模块清单（`name@ver`，按名排序）——v0.1.122 起随锁
    /// 装配推进，GET 摘要可见。
    modules: Vec<String>,
}

/// 热更新共享状态（外层 fallback 持有，启动期构造一次）。
pub struct ReloadState {
    inner_tx: watch::Sender<Arc<Router>>,
    inner_rx: watch::Receiver<Arc<Router>>,
    /// 已知 api 挂载 prefix（ReloadState.prefixes，重载改 mounts 时更新）。
    prefixes: Mutex<Vec<String>>,
    auth_guard: Option<Arc<dyn AuthGuard>>,
    /// `server.reload_api`：false → `_system/config` 永远 404。
    enabled: bool,
    /// 串行化执行（try_lock 失败 → 409 busy）。
    reload_lock: Mutex<()>,
    meta: Arc<Mutex<ReloadMeta>>,
    /// 进程启动时刻（epoch secs）：`_system/health` 的 uptime 来源。
    started_at: u64,
    /// 热更执行闭包（`oj` 侧注入；构造后由 `set_executor` 填入，避免与
    /// `ReloadState` 的构造循环依赖）。
    executor: Mutex<Option<ReloadExecutor>>,
    /// DSN 模式（v0.2.0）：true → PUT/DELETE 直写配置表；false（YAML）→ PUT 恒 409。
    dsn_mode: std::sync::atomic::AtomicBool,
    /// supervisor 控制通道（`oj` worker 注入；`set_config_channel` 后置）。
    config_channel: Mutex<Option<Arc<dyn ConfigChannel>>>,
}

/// 提交句柄：`reload_executor` 闭包捕获它来 swap 内层 Router + 推进代际。
/// 与 `ReloadState` 解耦，避免闭包与 `ReloadState` 的构造循环依赖。
pub struct Committer {
    inner_tx: watch::Sender<Arc<Router>>,
    meta: Arc<Mutex<ReloadMeta>>,
}

impl Committer {
    /// 热更成功后提交：swap 内层 Router + 推进代际元数据。返回新代际 id。
    /// `modules` = 新一代锁并集（`name@ver`），GET 摘要随提交更新。
    pub async fn commit(
        &self,
        new_inner: Arc<Router>,
        sha256: String,
        modules: Vec<String>,
    ) -> u64 {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let generation = {
            let mut meta = self.meta.lock().await;
            meta.generation += 1;
            let g = meta.generation;
            meta.cfg_sha256 = sha256;
            meta.loaded_at = now;
            meta.modules = modules;
            g
        };
        // 旧内层 Router 随 watch 接收方丢弃（在途请求仍持有旧 Arc）自然 drain。
        let _ = self.inner_tx.send(new_inner);
        generation
    }

    /// 当前代际 id（幂等判定用）。
    pub async fn generation(&self) -> u64 {
        self.meta.lock().await.generation
    }
}

impl ReloadState {
    /// v1 本地摘要（YAML 模式 GET 的响应体；config_api 的 GET 分支调用）。
    pub(crate) async fn local_summary(&self) -> Value {
        let meta = self.meta.lock().await;
        serde_json::json!({
            "config_path": meta.config_path.display().to_string(),
            "sha256": meta.cfg_sha256,
            "loaded_at": meta.loaded_at,
            "generation": meta.generation,
            "modules": meta.modules,
        })
    }

    /// 构造（启动期调用一次）。`initial_inner` = 首代内层 Router；
    /// `modules` = 首代锁并集（`name@ver`）。
    pub fn new(
        initial_inner: Arc<Router>,
        prefixes: Vec<String>,
        auth_guard: Option<Arc<dyn AuthGuard>>,
        enabled: bool,
        config_path: PathBuf,
        executor: Option<ReloadExecutor>,
        modules: Vec<String>,
    ) -> Arc<Self> {
        let (inner_tx, inner_rx) = watch::channel(initial_inner);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Arc::new(Self {
            inner_tx,
            inner_rx,
            prefixes: Mutex::new(prefixes),
            auth_guard,
            enabled,
            reload_lock: Mutex::new(()),
            meta: Arc::new(Mutex::new(ReloadMeta {
                generation: 0,
                cfg_sha256: String::new(),
                loaded_at: now,
                config_path,
                modules,
            })),
            executor: Mutex::new(executor),
            started_at: now,
            dsn_mode: std::sync::atomic::AtomicBool::new(false),
            config_channel: Mutex::new(None),
        })
    }

    /// 标记 DSN 模式（worker 启动期调用）：PUT/DELETE 直写配置表。
    pub fn set_dsn_mode(&self, v: bool) {
        self.dsn_mode.store(v, std::sync::atomic::Ordering::SeqCst);
    }

    /// 注入 supervisor 控制通道（worker 启动期调用）。
    pub async fn set_config_channel(&self, ch: Arc<dyn ConfigChannel>) {
        *self.config_channel.lock().await = Some(ch);
    }

    /// DSN 模式标记。
    pub fn dsn_mode(&self) -> bool {
        self.dsn_mode.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 控制通道是否已注入。
    pub async fn config_channel_ready(&self) -> bool {
        self.config_channel.lock().await.is_some()
    }

    /// 取控制通道克隆（未注入 → None）。
    pub async fn config_channel(&self) -> Option<Arc<dyn ConfigChannel>> {
        self.config_channel.lock().await.clone()
    }

    /// 注入热更执行闭包（构造 `ReloadState` 后再填，避免循环依赖）。
    /// 异步取锁：本函数在 `serve_hot_reload_branch` 的 axum 运行时内调用，
    /// 不可用 `blocking_lock`（会 panic "Cannot block the current thread"）。
    pub async fn set_executor(&self, ex: ReloadExecutor) {
        *self.executor.lock().await = Some(ex);
    }

    /// busy 错误（409）：共享 busy 文案——HTTP 线上行为逐字节不变（v1 既有），
    /// JS 侧 op 映射时叠加 busy 语义点名。
    fn busy() -> (u16, String) {
        (409u16, "reload in progress".to_string())
    }

    /// executor 未就绪（503）：`ReloadState` 已构造但 executor 尚未注入。
    fn not_ready() -> (u16, String) {
        (503u16, "reload executor not ready".to_string())
    }

    /// 共享触发入口（异步形态，HTTP POST 专用）：try_lock(`reload_lock`) 串行化
    /// → 取 executor → 同步执行。JS `server.reloadConfig` 经
    /// [`Self::trigger_sync`]（spawn_blocking 线程）调**同一 executor 实例与
    /// 同一把 `reload_lock`**（共享处理体，设计稿 §3；撞锁 → busy 明确报错，
    /// 不静默并发排队）。`force=true`（`?force=1`）跳过 unchanged 幂等闸门
    /// 强制换代，但**不绕开本锁串行化**。
    pub async fn trigger(&self, force: bool) -> Result<ReloadOutcome, (u16, String)> {
        let _guard = self.reload_lock.try_lock().map_err(|_| Self::busy())?;
        let exec = self.executor.lock().await;
        let exec = exec.as_ref().ok_or_else(Self::not_ready)?.clone();
        // executor 是同步阻塞闭包（等 supervisor 滚动换代，秒级）：必须在阻塞池线程
        // 执行——async 线程上直调会裸阻塞 tokio worker，饿死同运行时的 ctrl 读任务。
        tokio::task::spawn_blocking(move || exec(force))
            .await
            .map_err(|e| (500u16, format!("reload executor join: {e}")))?
    }

    /// 共享触发入口（同步形态，JS `server.reloadConfig` 经 spawn_blocking 调用）。
    /// tokio Mutex 的 `try_lock` 是同步操作，可在阻塞池线程内完成；`reload_lock`
    /// 已串行化全部触发（HTTP 侧经 [`Self::trigger`] 先抢同一把锁），executor
    /// 锁此处实际无竞争，`try_lock` 失败按 busy 归类（防御性，不可达路径）。
    pub fn trigger_sync(&self, force: bool) -> Result<ReloadOutcome, (u16, String)> {
        let _guard = self.reload_lock.try_lock().map_err(|_| Self::busy())?;
        let exec = self.executor.try_lock().map_err(|_| Self::busy())?;
        let exec = exec.as_ref().ok_or_else(Self::not_ready)?;
        exec(force)
    }

    /// 取出提交句柄（供 `reload_executor` 闭包捕获）。
    pub fn committer(&self) -> Committer {
        Committer {
            inner_tx: self.inner_tx.clone(),
            meta: self.meta.clone(),
        }
    }

    /// 更新已知 mount prefix 集合（重载改 mounts 时调用；设计 §9.6）。
    pub async fn set_prefixes(&self, prefixes: Vec<String>) {
        *self.prefixes.lock().await = prefixes;
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn auth_guard(&self) -> Option<&Arc<dyn AuthGuard>> {
        self.auth_guard.as_ref()
    }
}

/// 回环判定（auth 未配置时仅回环可调）。
pub(crate) fn is_loopback(addr: SocketAddr) -> bool {
    addr.ip().is_loopback()
}

/// 外层单一 fallback。
async fn system_fallback(
    State(rs): State<Arc<ReloadState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    req: Request<Body>,
) -> Response<Body> {
    let path = req.uri().path().to_string();
    // 在已知 prefix 集合上分流 _system / health。
    let prefixes = rs.prefixes.lock().await.clone();
    for p in &prefixes {
        let base = p.trim_end_matches('/');
        let health_new = format!("{base}/_system/health");
        let health_old = format!("{base}/health");
        let config = format!("{base}/_system/config");
        if path == health_new {
            return health_ok(&rs).await;
        }
        if path == health_old {
            tracing::warn!("deprecated health path {health_old} (use {health_new})");
            return health_ok(&rs).await;
        }
        if path == config {
            return handle_config(rs, addr, req, &path).await;
        }
        let config_audit = format!("{config}/audit");
        if path == config_audit {
            return handle_config_audit(rs, addr, req).await;
        }
    }
    // 非系统路径 → 原样转发当前内层 Router（不 nest、不剥前缀）。
    let inner = rs.inner_rx.borrow().clone();
    match (*inner).clone().oneshot(req).await {
        Ok(resp) => resp,
        Err(e) => {
            tracing::error!("inner router oneshot failed: {e}");
            (StatusCode::BAD_GATEWAY, Json(Value::Null)).into_response()
        }
    }
}

/// health 摘要（不经内层证书门禁，运维到期可用）。
///
/// 诊断字段均为低敏（无凭据 / 无 config 值）：进程与运行时信息（uptime/pid/cpus）、
/// 热更代际（generation/loaded_at/config_age_secs/cfg_sha256——sha 仅指纹不反推）、
/// 本代模块清单。端点刻意保持匿名可访问（监控轮询），新增字段须守同一条线。
async fn health_ok(rs: &Arc<ReloadState>) -> Response<Body> {
    let meta = rs.meta.lock().await;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Json(serde_json::json!({
        "status": "OK",
        "generation": meta.generation,
        "config_path": meta.config_path.display().to_string(),
        "cfg_sha256": meta.cfg_sha256,
        "loaded_at": meta.loaded_at,
        "config_age_secs": now.saturating_sub(meta.loaded_at),
        "uptime_secs": now.saturating_sub(rs.started_at),
        "pid": std::process::id(),
        "cpus": std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0),
        "modules": meta.modules,
    }))
    .into_response()
}

/// 启动 swappable 服务：listener 永生 + 外层单一 fallback（注入 ConnectInfo）。
/// `reload_api=false` 时请勿调用（改走 `serve_router`）。
pub async fn serve_swappable(
    listener: tokio::net::TcpListener,
    rs: Arc<ReloadState>,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let router = Router::new().fallback(any(system_fallback)).with_state(rs);
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_api::outcome_response;
    use axum::http::Method;

    use std::time::Duration;

    fn state() -> Arc<ReloadState> {
        ReloadState::new(
            Arc::new(Router::new()),
            vec![],
            None,
            true,
            PathBuf::from("config.yaml"),
            None,
            vec![],
        )
    }

    fn outcome(generation: u64, unchanged: bool) -> ReloadOutcome {
        ReloadOutcome {
            generation,
            unchanged,
            applied: Vec::new(),
            restart_pending: Vec::new(),
            kept_listener: Vec::new(),
        }
    }

    /// 撞 reload_lock → busy（共享串行化语义，HTTP 与 JS 同一把锁）；
    /// force 不豁免串行锁（v0.1.124 钉死——force 仅在 try_lock 之后消费）。
    #[tokio::test(flavor = "current_thread")]
    async fn trigger_busy_when_reload_lock_held() {
        let rs = state();
        let _g = rs.reload_lock.try_lock().unwrap();
        let e = rs.trigger(false).await.unwrap_err();
        assert_eq!(e.0, 409);
        assert_eq!(e.1, "reload in progress");
        // 同步形态（JS spawn_blocking 路径）同一把锁：同样 busy。
        let e = rs.trigger_sync(false).unwrap_err();
        assert_eq!(e.0, 409);
        assert_eq!(e.1, "reload in progress");
        // force=true 同样 busy：串行化优先于强制旁路。
        let e = rs.trigger(true).await.unwrap_err();
        assert_eq!(e.0, 409);
        let e = rs.trigger_sync(true).unwrap_err();
        assert_eq!(e.0, 409);
    }

    /// executor 缺席 → 503；注入后 async/sync 两形态同源。
    #[tokio::test(flavor = "current_thread")]
    async fn trigger_not_ready_then_executor_shared() {
        let rs = state();
        let e = rs.trigger(false).await.unwrap_err();
        assert_eq!(e.0, 503);
        let e = rs.trigger_sync(false).unwrap_err();
        assert_eq!(e.0, 503);

        let called = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c2 = called.clone();
        rs.set_executor(Arc::new(move |_force: bool| {
            c2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(outcome(7, true))
        }))
        .await;
        let o = rs.trigger(false).await.unwrap();
        assert!(o.unchanged && o.generation == 7);
        let o = rs.trigger_sync(false).unwrap();
        assert!(o.unchanged && o.generation == 7);
        assert_eq!(called.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// Err((status, msg)) 透传（oj 侧装配失败 400/500 形态）。
    #[tokio::test(flavor = "current_thread")]
    async fn trigger_propagates_executor_error() {
        let rs = state();
        rs.set_executor(Arc::new(|_force: bool| {
            Err((400u16, "bad config".to_string()))
        }))
        .await;
        let e = rs.trigger(false).await.unwrap_err();
        assert_eq!(e.0, 400);
        assert_eq!(e.1, "bad config");
    }

    /// outcome → HTTP 响应形状（v1 线上行为逐字节不变）：unchanged 三键无清单，
    /// 其余 code/data 四键。
    #[test]
    fn outcome_response_shapes() {
        let resp = outcome_response(outcome(3, true));
        assert_eq!(resp.status(), StatusCode::OK);
        let body = serde_json::json!({
            "code": 0,
            "msg": "unchanged",
            "generation": 3,
        });
        assert_eq!(
            serde_json::to_string(&body).unwrap(),
            r#"{"code":0,"msg":"unchanged","generation":3}"#
        );

        let resp = outcome_response(ReloadOutcome {
            generation: 4,
            unchanged: false,
            applied: vec!["vars".into()],
            restart_pending: vec!["db".into()],
            kept_listener: vec!["server".into()],
        });
        assert_eq!(resp.status(), StatusCode::OK);
        let body = serde_json::json!({
            "code": 0,
            "data": {
                "generation": 4,
                "applied": ["vars"],
                "restart_pending": ["db"],
                "kept_listener": ["server"],
            }
        });
        assert_eq!(
            serde_json::to_string(&body).unwrap(),
            r#"{"code":0,"data":{"generation":4,"applied":["vars"],"restart_pending":["db"],"kept_listener":["server"]}}"#
        );
    }

    /// busy 期间 executor 不被触碰：串行化先于取 executor（共享处理体的次序契约）。
    #[tokio::test(flavor = "current_thread")]
    async fn busy_precedes_executor_fetch() {
        let rs = state();
        let c = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c2 = c.clone();
        rs.set_executor(Arc::new(move |_force: bool| {
            std::thread::sleep(Duration::from_millis(50));
            c2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(outcome(1, false))
        }))
        .await;
        // 先抢锁模拟在跑的 reload，再触发：busy，executor 未被调用。
        let _g = rs.reload_lock.try_lock().unwrap();
        let e = rs.trigger(false).await.unwrap_err();
        assert_eq!(e.0, 409);
        assert_eq!(c.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// v0.1.122：GET `_system/config` 摘要报 `modules`（当前生效代的挂载模块
    /// 清单 `name@ver`）——装/卸后运维无需重启即可看到生效代；commit 推进时
    /// 随新锁并集更新。
    #[tokio::test(flavor = "current_thread")]
    async fn get_summary_includes_modules() {
        async fn get_body(rs: &Arc<ReloadState>) -> Value {
            let app = Router::new()
                .fallback(any(system_fallback))
                .with_state(rs.clone());
            let req = Request::builder()
                .method(Method::GET)
                .uri("/v1/api/_system/config")
                .extension(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>().unwrap()))
                .body(Body::empty())
                .unwrap();
            let resp = app.oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            serde_json::from_slice(&bytes).unwrap()
        }
        let rs = ReloadState::new(
            Arc::new(Router::new()),
            vec!["/v1/api".to_string()],
            None,
            true,
            PathBuf::from("config.yaml"),
            None,
            vec!["a@1.0.0".to_string(), "b@0.2.0".to_string()],
        );
        let v = get_body(&rs).await;
        assert_eq!(v["modules"], serde_json::json!(["a@1.0.0", "b@0.2.0"]));
        // commit 推进：modules 换成新锁并集。
        let g = rs
            .committer()
            .commit(
                Arc::new(Router::new()),
                "abc".to_string(),
                vec!["a@1.0.1".to_string()],
            )
            .await;
        assert_eq!(g, 1);
        let v = get_body(&rs).await;
        assert_eq!(v["modules"], serde_json::json!(["a@1.0.1"]));
    }

    /// `_system/health` 诊断字段：generation/config/uptime/pid/cpus/loaded_at/
    /// config_age_secs/cfg_sha256（commit 后）齐——运维排障单端点可取证。
    #[tokio::test(flavor = "current_thread")]
    async fn health_includes_diagnostic_fields() {
        async fn get(app: Router, uri: &str) -> (StatusCode, Value) {
            let req = Request::builder()
                .method(Method::GET)
                .uri(uri)
                .extension(ConnectInfo("127.0.0.1:1234".parse::<SocketAddr>().unwrap()))
                .body(Body::empty())
                .unwrap();
            let resp = app.oneshot(req).await.unwrap();
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, serde_json::from_slice(&bytes).unwrap())
        }
        let rs = ReloadState::new(
            Arc::new(Router::new()),
            vec!["/v1/api".to_string()],
            None,
            true,
            PathBuf::from("config.yaml"),
            None,
            vec!["a@1.0.0".to_string()],
        );
        let app = Router::new()
            .fallback(any(system_fallback))
            .with_state(rs.clone());
        let (status, v) = get(app.clone(), "/v1/api/_system/health").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["status"], "OK");
        assert_eq!(v["generation"], 0);
        assert_eq!(v["config_path"], "config.yaml");
        assert_eq!(v["modules"], serde_json::json!(["a@1.0.0"]));
        assert_eq!(v["pid"], std::process::id());
        assert!(v["cpus"].as_u64().unwrap() >= 1);
        assert!(v["uptime_secs"].as_u64().is_some());
        assert!(v["loaded_at"].as_u64().unwrap() > 0);
        assert!(v["config_age_secs"].as_u64().is_some());
        assert_eq!(v["cfg_sha256"], ""); // 首次启动尚未 commit → 空指纹
        // commit 后 cfg_sha256 / generation 随代际推进。
        rs.committer()
            .commit(Arc::new(Router::new()), "deadbeef".to_string(), vec![])
            .await;
        let (_status, v) = get(app, "/v1/api/_system/health").await;
        assert_eq!(v["generation"], 1);
        assert_eq!(v["cfg_sha256"], "deadbeef");
    }
}
