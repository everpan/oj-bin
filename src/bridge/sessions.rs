// resolve_relative / resolve_alias 一并导出：oj build 的导入实化用**同一份探针**，
// 使 dev 与 release 对同一 specifier 命中同一文件（dev 能跑 release 炸的一类缺陷）。
// 模块索引：源码树 → 模块根 → 模块名 / URL 前缀。运行期（别名解析）与构建期（导入实化、
// 路由、检查）共用同一份发现结果，避免「dev 认、build 不认」的分叉。
use std::sync::Arc;

use deno_core::JsRuntime;
use deno_core::error::CoreError;

use super::http::RequestInfo;

use super::state::*;
use super::{Bridge, Capture};

/// driver 执行脚本（perf F2）：把框架生成的 body 以 JSON 字面量塞进
/// `globalThis.__ojBody`，调常驻 `__ojRun`（bootstrap；strict direct eval + 异常
/// 经 op_driver_error 回传）。每请求只编译这段两行小 script，不再装载 side module。
pub(crate) fn driver_script(body: &str) -> String {
    let body_lit = serde_json::to_string(body).unwrap_or_else(|_| "\"\"".into());
    format!("globalThis.__ojBody = {body_lit};\n__ojRun();\n")
}

/// 内省超时：坏模块顶层死循环不挂死启动。
/// ponytail: 常量而非配置；真有 >2s 的合法顶层模块再加 server.introspect_timeout。
pub const INTROSPECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// WS 会话连接阶段超时（模块加载 + 首次求值；与内省同量级）。
pub const WS_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// WS 帧执行结果：HTTP 捕获 + ws.send 集合 + ws.close 置位。
#[derive(Debug, Default)]
pub struct WsOutcome {
    pub capture: Capture,
    pub sends: Vec<WsSend>,
    pub close: Option<(u16, String)>,
}

/// 一条待写出帧（v0.1.16 二进制支持）：ws.send 文本 / 二进制与 bus 广播帧共用同一
/// 管道（ws_sends → WsOutcome → server resp 通道 → Writer），帧类型在此定型：
/// Text → WebSocket text 帧；Binary → WebSocket binary 帧（opcode 0x2）。
/// Close（v0.1.140）：ws.close(code, reason) 的显式关闭帧——4000-4999 应用保留段 =
/// 「不可重试」语义（y-websocket 类客户端在该段停重连）；hub/bus 通道不产生此变体。
#[derive(Clone, Debug, PartialEq)]
pub enum WsSend {
    Text(String),
    Binary(Vec<u8>),
    Close(u16, String),
}

/// 池化任务驻留会话（PRD v2 §6.2/6.3）：模块已加载、setup 已执行，模块作用域 = 任务 ctx。
/// `!Send`：钉在 TaskPool Worker 线程的 current_thread runtime 上；**永不还池**。
pub struct TaskSession {
    pub(crate) rt: JsRuntime,
    pub(crate) kill: Arc<super::runtime::KillSwitch>,
}

impl std::fmt::Debug for TaskSession {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("TaskSession").finish_non_exhaustive()
    }
}

impl TaskSession {
    /// 触发一个任务钩子（loop_body / teardown）。重置 per-call ReqState、武装看门狗、
    /// 调 `__task_call(hook)`、排空 event loop。超时 → runtime 已被 terminate（毒化），
    /// 调用方必须丢弃会话（teardown 不承诺，Rust Drop 兜底——FR-LT-005）。
    pub async fn fire(&mut self, hook: &str, timeout: std::time::Duration) -> Result<(), RunError> {
        {
            let op_state = super::runtime::op_state(&self.rt);
            let mut g = op_state.borrow_mut();
            let assembly = g.borrow::<Arc<StableState>>().assembly_snapshot();
            let rs = g.borrow_mut::<ReqState>();
            rs.reset(RequestInfo::default());
            // 任务侧驾（非 checkout 路径）：重置后按当前槽代重钉，钩子里的 db/守卫 op
            // 才有本代装配可读（与 op_client_dispatch 同口径）。
            rs.assembly = Some(assembly);
        }
        let handle = self.rt.v8_isolate().thread_safe_handle();
        self.kill.arm(handle, timeout);
        let hook_lit = serde_json::to_string(hook).unwrap_or_else(|_| "\"\"".into());
        let code = format!("globalThis.__task_call({hook_lit});");
        let result = match self.rt.execute_script("task_event.js", code) {
            Ok(_) => {
                self.rt
                    .run_event_loop(deno_core::PollEventLoopOptions::default())
                    .await
            }
            Err(e) => Err(CoreError::from(e)),
        };
        if self.kill.disarm() {
            return Err(RunError::Timeout);
        }
        result.map_err(RunError::Core)?;
        Self::finalize_tx_pub(&self.rt).await;
        Ok(())
    }

    pub(crate) async fn finalize_tx_pub(rt: &JsRuntime) {
        Bridge::finalize_tx(rt).await;
    }
}

/// WS 驻留会话：每连接独占的 runtime（模块已加载、钩子已装配）。
/// `!Send`：整条生命周期钉在 ws-js 线程的 current_thread runtime 上。
/// **永不还池**——模块作用域持有连接状态，复用会串连接；连接结束直接 drop
/// （每帧 drain event loop，正常路径 drop 前无悬挂句柄；超时毒化路径同
/// run_ws：直接丢弃）。帧池模型（spec 2026-09-09）下由 frame_pool 的 Worker 持有。
pub struct WsSession {
    pub(crate) rt: JsRuntime,
    pub(crate) kill: Arc<super::runtime::KillSwitch>,
}

// JsRuntime 非 Debug；测试 unwrap_err 需要 Debug（仅输出形态，不含 runtime 内部）。
impl std::fmt::Debug for WsSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WsSession").finish_non_exhaustive()
    }
}

impl WsSession {
    /// 触发一个生命周期事件（connection/message/close/error）。逐帧执行逻辑统一在
    /// frame_pool 的 `ws_event`（conn=0、无外置 state 的每连接独占形态）；
    /// server 的 v0.1.9 帧循环仍在用，Task 6 帧池接线后随本路径退役。
    /// 超时 → runtime 已被 terminate（毒化），调用方必须丢弃会话断连。
    pub async fn fire(
        &mut self,
        ev: &str,
        req: RequestInfo,
        timeout: std::time::Duration,
    ) -> Result<WsOutcome, RunError> {
        super::frame_pool::ws_event(self, 0, ev, &req, &serde_json::Value::Null, timeout)
            .await
            .map(|(o, _)| o)
    }
}

/// handler 执行错误：区分超时熔断（408）与普通失败（500）。
#[derive(Debug)]
pub enum RunError {
    Timeout,
    /// PR-4：isolate 堆限额触发（超限被 terminate + isolate 丢弃，不回池）。
    Oom {
        limit: usize,
    },
    Core(CoreError),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::Timeout => write!(f, "handler execution timed out"),
            RunError::Oom { limit } => write!(
                f,
                "js heap limit exceeded (limit {limit} bytes; server.js_heap_limit_bytes)"
            ),
            RunError::Core(e) => write!(f, "{e}"),
        }
    }
}

/// 启动 DevTools inspector：借一个 runtime 取其 inspector 句柄并起 WS 服务。
/// 仅当 `inspect=true` 构造时有效；addr 形如 `127.0.0.1:9229`。
pub async fn start_inspector(
    bridge: &Bridge,
    addr: std::net::SocketAddr,
) -> tokio::task::JoinHandle<()> {
    match bridge.inspector().await {
        Some(insp) => super::inspector::spawn(insp, addr),
        None => {
            tracing::warn!(target: "inspector", "inspector not enabled at construction");
            tokio::task::spawn_local(async {})
        }
    }
}

// run_module 系测试持 TRANSPILE_TEST_LOCK 跨 await（current_thread 单线程，安全）。
