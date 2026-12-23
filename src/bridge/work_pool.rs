//! Worker isolate 数据平面（P0）：载荷/错误信封冻结形状 + slab 字节预算 + 接收缓冲。
//! 纯 Rust 无 V8；WorkerManager（Task 2）与 JS ops（Task 3）只消费本模块签名。

use deno_core::{JsBuffer, JsRuntime, OpState, PollEventLoopOptions, ToJsBuffer, op2};
use deno_error::JsErrorBox;
use futures::FutureExt;
use serde_json::Value;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::Bridge;
use super::ReqState;
use super::StableState;
use super::module_loader::versioned_specifier;
use super::transpile;

/// 工单载荷：JSON 主体 + 可选二进制附件（worker 入参与回包同形）。
#[derive(Debug, Clone, PartialEq)]
pub struct WorkPayload {
    pub json: Value,
    pub bytes: Option<Vec<u8>>,
}

/// 回包与载荷同形（名字冻结给 Task 2/3 消费）。
pub type Reply = WorkPayload;

/// 错误类别（信封 kind 字面量冻结，spec §5.1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Handler,
    Budget,
    Oom,
    Crashed,
    Terminated,
    Overweight,
    Busy,
}

impl ErrorKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Handler => "handler",
            Self::Budget => "budget",
            Self::Oom => "oom",
            Self::Crashed => "crashed",
            Self::Terminated => "terminated",
            Self::Overweight => "overweight",
            Self::Busy => "busy",
        }
    }
}

/// 统一错误信封：worker 失败经 complete/take 流回调用方。
#[derive(Debug, Clone, PartialEq)]
pub struct ErrorEnvelope {
    pub kind: ErrorKind,
    pub message: String,
    pub data: Option<Value>,
}

impl ErrorEnvelope {
    /// JS 面形状（冻结）：`{error:true,kind,message,data?}`——data 缺省时省键，
    /// 让 JS 侧 `!("data" in err)` 可判空。
    pub fn to_js(&self) -> Value {
        let mut v = serde_json::json!({
            "error": true,
            "kind": self.kind.as_str(),
            "message": self.message,
        });
        if let Some(d) = &self.data {
            v["data"] = d.clone();
        }
        v
    }
}

/// 载荷字节数单一事实（json 序列化长度 + bytes 长度）：slab 记账与入口闸共用，
/// 两处各算一套必然漂移。
pub fn payload_len(p: &WorkPayload) -> u64 {
    // Value 序列化不失败；防御性按 0 计，不夸大不缩小预算口径。
    let json_len = serde_json::to_vec(&p.json)
        .map(|v| v.len() as u64)
        .unwrap_or(0);
    let bytes_len = p.bytes.as_ref().map_or(0, |b| b.len() as u64);
    json_len + bytes_len
}

/// 字节预算拒绝：limit = 预算上限；got = 若收下将占用的总字节（含已在账部分）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverBudget {
    pub limit: u64,
    pub got: u64,
}

struct Slot {
    /// 记账中的载荷字节；mark_cancel 即归还清零。
    bytes: u64,
    cancelled: bool,
    result: Option<Result<Reply, ErrorEnvelope>>,
}

#[derive(Default)]
struct SlabInner {
    /// Σ slot.bytes（在账字节）；post/mark_cancel/take 三处维护。
    in_flight: u64,
    /// seq → 条目。单调 seq 稀疏无界，Slab 的 vacant 槽复用模型不适用，用 map。
    slots: HashMap<u64, Slot>,
}

/// 工单 slab：seq → 条目，in-flight 字节全局受 cap 约束。
/// post 预算判定先于 seq 分配（拒绝即零痕迹）；取消的条目迟到 complete 不复活。
/// seq 由全局 `AtomicU64` 计数器分配（v0.1.149 P0 裁决：跨 take/cancel 周期严格
/// 递增不复用——复用会让迟到的 slab.complete 写进新工单的条目）。
pub struct WorkSlab {
    cap_bytes: u64,
    seq_counter: AtomicU64,
    inner: Mutex<SlabInner>,
}

impl WorkSlab {
    pub fn with_cap(cap_bytes: u64) -> Self {
        Self {
            cap_bytes,
            seq_counter: AtomicU64::new(0),
            inner: Mutex::new(SlabInner::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, SlabInner> {
        // panic=unwind 下毒锁收敛为可恢复，不放大 worker panic。
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn post(&self, payload: &WorkPayload) -> Result<u64, OverBudget> {
        let len = payload_len(payload);
        let mut inner = self.lock();
        let got = inner.in_flight + len;
        if got > self.cap_bytes {
            return Err(OverBudget {
                limit: self.cap_bytes,
                got,
            });
        }
        // 预算通过才分配 seq——拒绝路径零痕迹。
        inner.in_flight = got;
        let seq = self.seq_counter.fetch_add(1, Ordering::Relaxed);
        inner.slots.insert(
            seq,
            Slot {
                bytes: len,
                cancelled: false,
                result: None,
            },
        );
        Ok(seq)
    }

    /// 死亡广播（v0.1.149 P0 裁决新增）：对所有未完成、未取消的条目 complete
    /// 死亡信封——已完成的条目不动（不覆盖真实结果），已取消的经 complete 收殓。
    pub fn broadcast_dead(&self, env: ErrorEnvelope) {
        let pending: Vec<u64> = {
            let inner = self.lock();
            inner
                .slots
                .iter()
                .filter(|(_, s)| s.result.is_none())
                .map(|(seq, _)| *seq)
                .collect()
        };
        for seq in pending {
            self.complete(seq, Err(env.clone()));
        }
    }

    /// 置取消位并归还记账字节；条目残骸由 complete/take 顺路收殓。
    pub fn mark_cancel(&self, seq: u64) {
        let mut inner = self.lock();
        let released = inner.slots.get_mut(&seq).map(|slot| {
            slot.cancelled = true;
            std::mem::take(&mut slot.bytes)
        });
        if let Some(b) = released {
            inner.in_flight -= b;
        }
    }

    pub fn complete(&self, seq: u64, result: Result<Reply, ErrorEnvelope>) {
        let mut inner = self.lock();
        // 已取消（收殓残骸）/ 已取走（条目不在）= no-op。
        if let Some(slot) = inner.slots.get_mut(&seq) {
            if slot.cancelled {
                inner.slots.remove(&seq);
            } else {
                slot.result = Some(result);
            }
        }
    }

    /// 仅当条目在且尚无结果时写入（消息边界「无回包」兜底用，评审修复）：
    /// 不覆写回包/error 已写入的真实结果；已取消条目收殓（同 complete 残骸路径）。
    /// 返回是否真实写入。
    pub fn complete_if_pending(&self, seq: u64, result: Result<Reply, ErrorEnvelope>) -> bool {
        let mut inner = self.lock();
        match inner.slots.get_mut(&seq) {
            Some(slot) if slot.result.is_none() => {
                if slot.cancelled {
                    let bytes = std::mem::take(&mut slot.bytes);
                    inner.in_flight -= bytes;
                    inner.slots.remove(&seq);
                } else {
                    slot.result = Some(result);
                }
                true
            }
            _ => false,
        }
    }

    pub fn take(&self, seq: u64) -> Option<Result<Reply, ErrorEnvelope>> {
        let mut inner = self.lock();
        let slot = inner.slots.get_mut(&seq)?;
        let done = slot.result.take();
        if done.is_none() && !slot.cancelled {
            // 未完成：条目留位（complete 仍可写入），不消费。
            return None;
        }
        let bytes = std::mem::take(&mut slot.bytes);
        inner.in_flight -= bytes;
        inner.slots.remove(&seq);
        done
    }

    pub fn poll_done(&self, seq: u64) -> bool {
        self.lock()
            .slots
            .get(&seq)
            .is_some_and(|s| s.result.is_some())
    }

    pub fn in_flight_bytes(&self) -> u64 {
        self.lock().in_flight
    }
}

/// Worker → 调用方的结果接收缓冲：字节上限 + close 终态（调用方离场不再收新结果）。
pub struct RecvBuffer {
    cap_bytes: u64,
    inner: Mutex<RecvInner>,
}

struct RecvInner {
    closed: bool,
    /// Σ 队列内载荷字节。
    bytes: u64,
    q: VecDeque<Reply>,
}

impl RecvBuffer {
    pub fn with_cap(cap_bytes: u64) -> Self {
        Self {
            cap_bytes,
            inner: Mutex::new(RecvInner {
                closed: false,
                bytes: 0,
                q: VecDeque::new(),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, RecvInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn push(&self, reply: Reply) -> Result<(), OverBudget> {
        let len = payload_len(&reply);
        let mut inner = self.lock();
        let got = inner.bytes + len;
        // closed 按超预算一口拒——调用方离场语义与字节闸同走一条错误通道。
        if inner.closed || got > self.cap_bytes {
            return Err(OverBudget {
                limit: self.cap_bytes,
                got,
            });
        }
        inner.bytes = got;
        inner.q.push_back(reply);
        Ok(())
    }

    pub fn take(&self) -> Option<Reply> {
        let mut inner = self.lock();
        if inner.closed {
            return None;
        }
        let r = inner.q.pop_front()?;
        inner.bytes -= payload_len(&r);
        Some(r)
    }

    /// 终态观测（v0.1.149 P0 裁决新增）：RecvTicket::next 依赖它区分
    /// 「空但开放（继续等）」与「closed（返回死亡信封）」。
    pub fn is_closed(&self) -> bool {
        self.lock().closed
    }

    pub fn close(&self) {
        let mut inner = self.lock();
        // 离场即弃：take 此后恒 None，滞留结果不留账。
        inner.closed = true;
        inner.q.clear();
        inner.bytes = 0;
    }
}

// ===== 控制面（v0.1.149 P0 Task 2）：WorkerManager + worker 线程 =====

/// dispatch 脚本名（execute_script 的 name 参数，仅诊断用）。
/// v0.1.149 P0 Task 3 起 worker 侧胶水（`__ojWorkerDispatch` / `postMessage` /
/// `__ojWorker`）全部在 bootstrap.js（worker runtime 同样装载 bridge_ext），
/// Task 2 的自嵌 WORKER_DRIVER_JS + stringify 回读通道已退役。
const MSG_SCRIPT: &str = "oj_worker_dispatch.js";

/// ticket 轮询的 yield 预算与退避（照抄 ffi.rs await_ffi：前 64 轮 yield_now，
/// 之后 500µs 睡眠——快操作零延迟，慢操作不烧核）。
const TICKET_SPIN_BUDGET: u32 = 64;
const TICKET_BACKOFF: Duration = Duration::from_micros(500);

/// 看门狗 terminate 后的兜底 event loop 窗口（SIGSEGV 纪律，run_task 同款；
/// 未轮询完 event loop 的 isolate 析构有 V8 句柄错误前科）。
const DRAIN_WINDOW: Duration = Duration::from_secs(1);

/// spawn 等待 entry 装载回执的上界：装载自臂 budget + boot 自臂 2s + 余量。
/// 正常启动毫秒级；超界只在病态 entry 上发生（线程侧 funnel 保证名额最终归还）。
fn startup_wait(budget: Duration) -> Duration {
    budget + super::runtime::BOOT_TIMEOUT + Duration::from_secs(5)
}

/// Bridge 工厂：worker 线程内调用 `(make)()` 得 Bridge → `stable()` 取共享状态 →
/// 即刻 drop Bridge（池与看门狗随之释放）。工厂本体 Send+Sync，产物 Bridge 不跨线程。
pub type BridgeMake = Arc<dyn Fn() -> Bridge + Send + Sync>;

/// worker plane 的预算面（config `work:` 段 → 运行期参数）。
#[derive(Debug, Clone)]
pub struct WorkLimits {
    /// worker isolate 并发上限。
    pub max_workers: usize,
    /// 单笔工单看门狗（post 未指定 budget 时的缺省；entry 装载期亦用此自臂）。
    pub budget: Duration,
    /// 单条消息（载荷或回包）字节上限。实际生效的**投递口**闸 =
    /// min(本值, worker 生效堆限额/2)——heap 50% 前置闸（v0.1.150 P1a，spec §5.1）；
    /// worker 无生效限额时即本值。
    pub max_message_bytes: u64,
    /// 全部 in-flight 工单字节总上限（slab 记账口径）。
    pub max_slab_bytes: u64,
    /// 空 worker 退役时长。
    pub idle_ttl: Duration,
    /// spawn 显式 heap_limit=None 时的兜底堆上限（装配期注入；仍 None → 回落
    /// `stable.js_heap_limit`，再 None → 不限额）。
    pub default_heap: Option<usize>,
}

impl WorkLimits {
    pub fn from_cfg(cfg: &crate::config::WorkCfg, default_heap: Option<usize>) -> Self {
        Self {
            max_workers: cfg.max_workers,
            budget: Duration::from_millis(cfg.budget_ms),
            max_message_bytes: cfg.max_message_bytes,
            max_slab_bytes: cfg.max_slab_bytes,
            idle_ttl: Duration::from_secs(cfg.idle_ttl_secs),
            default_heap,
        }
    }
}

/// spawn 失败（同步可见：entry 缺失 / entry 装载崩溃）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnError {
    EntryNotFound(String),
    EntryCrashed(String),
    /// 容量耗尽（live 达 max_workers）——非 entry 故障，独立变体免得报成
    /// "worker entry crashed" 误导排查（内层消息文案仍 spec 冻结）。
    Limit(String),
}

impl std::fmt::Display for SpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EntryNotFound(m) => write!(f, "worker entry not found: {m}"),
            Self::EntryCrashed(m) => write!(f, "worker entry crashed: {m}"),
            // 逐字输出冻结文案（worker limit reached (live=N, max=M)）。
            Self::Limit(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for SpawnError {}

/// post/recv 拒绝（Busy/Unknown 为纯门禁；Dead/Overweight 带完整信封）。
#[derive(Debug, Clone, PartialEq)]
pub enum PostError {
    Busy,
    Dead(ErrorEnvelope),
    Unknown,
    Overweight(ErrorEnvelope),
}

impl std::fmt::Display for PostError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => write!(f, "worker busy"),
            Self::Dead(e) => write!(f, "worker dead: {} ({})", e.kind.as_str(), e.message),
            Self::Unknown => write!(f, "unknown worker"),
            Self::Overweight(e) => {
                write!(
                    f,
                    "worker message overweight: {} ({})",
                    e.kind.as_str(),
                    e.message
                )
            }
        }
    }
}

impl std::error::Error for PostError {}

/// 投递给 worker 循环的入站消息（tokio mpsc；worker 自身 runtime 上 await）。
enum Inbound {
    /// 工单：slab 已记账的 seq + JSON 主体 + 可选二进制附件 + 本笔看门狗预算。
    Msg {
        seq: u64,
        json: Value,
        bytes: Option<Vec<u8>>,
        budget: Duration,
    },
    /// 停机（manager terminate / shutdown / Drop）：唤醒停靠在 recv 的 worker。
    Die,
}

/// worker 共享核心：线程体与 manager 两侧共持（字段级别均无 await 跨锁）。
struct WorkerCore {
    id: u64,
    /// spawn 时的 manager 换代计数（`sweep_generation` 只杀小于该值的旧代）。
    generation: u64,
    busy: AtomicBool,
    dead: AtomicBool,
    /// 消息边界 terminate 标记（sweep_generation 对忙者置位；dispatch 回到边界自查）。
    retire: AtomicBool,
    /// 死亡收殓一次性闸（broadcast_dead + recv.close 只跑一遍）。
    finalized: AtomicBool,
    /// 死亡信封（first-writer-wins：terminate 先写则 worker 死亡时沿用）。
    death: Arc<Mutex<Option<ErrorEnvelope>>>,
    /// 看门狗：worker 启动即 take 走（watchdog 生命周期 = worker 生命周期），
    /// exit 时 drop → 看门狗线程 join，不残留。
    kill: Mutex<Option<Arc<super::runtime::KillSwitch>>>,
    /// 在跑 isolate 的跨线程句柄（终审#4）：worker 线程启动时入库，退出路径
    /// （含 unwind，经 `IsolateGate`）**先于 isolate 析构**清槽。manager 对忙者
    /// terminate 时在锁内取用——绝不打在已析构 isolate 上（SIGSEGV 纪律）。
    isolate: Mutex<Option<deno_core::v8::IsolateHandle>>,
    tx: tokio::sync::mpsc::UnboundedSender<Inbound>,
    slab: Arc<WorkSlab>,
    recv: Arc<RecvBuffer>,
    /// 最近活动时刻（post 与 dispatch 完成各更新一次；sweep_idle 依据）。
    last_active: Mutex<Instant>,
    /// spawn 链生效堆限额（显式参 → limits.default_heap → stable 回落）。
    /// heap 50% 前置闸（post overweight 判定）取值处；`usize::MAX` = 不限额 →
    /// 闸仅 max_message_bytes。worker_main 解析出稳定缺省（stable.js_heap_limit）
    /// 后**回写**本字段（`AtomicUsize`）——否则 default_heap=None 的装配下闸与
    /// isolate 实际限额不同源，min(max_message, heap/2) 契约静默放宽（v0.1.154
    /// 审查 nit）。
    heap: AtomicUsize,
}

struct WorkerEntry {
    core: Arc<WorkerCore>,
    /// join 收口句柄（仅 shutdown_join 取用；terminate 不 join）。
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

/// isolate 句柄出闸守卫（终审#4）：manager 侧 `terminate_execution` 的句柄只在
/// isolate 存活期间可用。Drop 清槽且**先于 rt 析构**——守卫声明在 rt 之后，作用域
/// 退出按声明逆序析构（含 unwind 路径），清槽永远赶在 isolate 析构之前。
struct IsolateGate<'a>(&'a WorkerCore);

impl Drop for IsolateGate<'_> {
    fn drop(&mut self) {
        *self.0.isolate.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// worker isolate 管理器：每 worker = 独立 OS 线程 + own current_thread tokio runtime
/// + own JsRuntime（从 StableState 派生）。Send+Sync；主侧拉取式投递（post → mpsc）。
pub struct WorkerManager {
    make: BridgeMake,
    limits: WorkLimits,
    workers: Mutex<HashMap<u64, WorkerEntry>>,
    next_id: AtomicU64,
    /// 换代计数（1 起；`bump_generation` 递增，新 spawn 记当前值）。
    generation: AtomicU64,
    /// 存活名额（含启动中预留；与 dead 的 false→true 翻转严格一增一减成对）。
    live: Arc<AtomicUsize>,
}

impl WorkerManager {
    /// 构造。**不持 StableState**——worker 线程内 `(make)()` 得 Bridge → `stable()`
    /// 取，再 drop Bridge，避免 Extras 装配鸡生蛋。
    pub fn new(make: BridgeMake, limits: WorkLimits) -> Arc<Self> {
        Arc::new(Self {
            make,
            limits,
            workers: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            generation: AtomicU64::new(1),
            live: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// 存活（含启动中）worker 数。
    pub fn live(&self) -> usize {
        self.live.load(Ordering::SeqCst)
    }

    /// worker 是否在处理工单（诊断/测试观测口；未知 id = false）。
    pub fn busy(&self, id: u64) -> bool {
        let workers = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        workers
            .get(&id)
            .is_some_and(|e| e.core.busy.load(Ordering::SeqCst))
    }

    /// worker 是否已死——未知 id（从未存在 / 已清扫）视为已死。句柄表 reap 用。
    pub fn is_dead(&self, id: u64) -> bool {
        let workers = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        workers
            .get(&id)
            .map(|e| e.core.dead.load(Ordering::SeqCst))
            .unwrap_or(true)
    }

    /// 当前换代计数。
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// 递增换代计数（此后新 spawn 记新值；旧代由 `sweep_generation` 清扫）。
    pub fn bump_generation(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    /// 拉起一个 worker（独立线程）。entry 装载结果经线程内回执通道**同步可见**：
    /// 装载错 → `EntryCrashed`；缺文件 → `EntryNotFound`；超 `max_workers` →
    /// `Limit("worker limit reached (live=N, max=M)")`（文案 spec 冻结）。
    pub fn spawn(&self, entry: &Path, heap_limit: Option<usize>) -> Result<u64, SpawnError> {
        if !entry.exists() {
            return Err(SpawnError::EntryNotFound(entry.display().to_string()));
        }
        let (report_tx, report_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let mut workers = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        let live_now = self.live.load(Ordering::SeqCst);
        if live_now >= self.limits.max_workers {
            return Err(SpawnError::Limit(format!(
                "worker limit reached (live={live_now}, max={})",
                self.limits.max_workers
            )));
        }
        // 名额即预留：与「dead 的 false→true 翻转」侧的减严格成对（spawn 失败回执 /
        // terminate / 线程死亡三路都以同一种 guarded swap 归还）。
        self.live.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let core = Arc::new(WorkerCore {
            id,
            generation: self.generation.load(Ordering::SeqCst),
            busy: AtomicBool::new(false),
            dead: AtomicBool::new(false),
            retire: AtomicBool::new(false),
            finalized: AtomicBool::new(false),
            death: Arc::new(Mutex::new(None)),
            kill: Mutex::new(Some(super::runtime::KillSwitch::spawn())),
            isolate: Mutex::new(None),
            tx,
            slab: Arc::new(WorkSlab::with_cap(self.limits.max_slab_bytes)),
            recv: Arc::new(RecvBuffer::with_cap(self.limits.max_slab_bytes)),
            last_active: Mutex::new(Instant::now()),
            heap: AtomicUsize::new(
                heap_limit
                    .or(self.limits.default_heap)
                    .unwrap_or(usize::MAX),
            ),
        });
        let thread = std::thread::Builder::new()
            .name(format!("oj-worker-{id}"))
            .spawn({
                let make = self.make.clone();
                let limits = self.limits.clone();
                let live = self.live.clone();
                let core = core.clone();
                let entry = entry.to_path_buf();
                move || worker_thread(make, limits, entry, heap_limit, core, rx, report_tx, live)
            })
            .map_err(|e| {
                self.live.fetch_sub(1, Ordering::SeqCst);
                SpawnError::EntryCrashed(format!("thread spawn: {e}"))
            })?;
        // 先入册再等回执：回执 Err 时经 mark_spawn_failed 置死（此后 post → Dead）。
        workers.insert(
            id,
            WorkerEntry {
                core,
                thread: Mutex::new(Some(thread)),
            },
        );
        drop(workers);
        match report_rx.recv_timeout(startup_wait(self.limits.budget)) {
            Ok(Ok(())) => Ok(id),
            Ok(Err(msg)) => {
                self.mark_spawn_failed(id, env(ErrorKind::Crashed, msg.clone()));
                Err(SpawnError::EntryCrashed(msg))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                Err(SpawnError::EntryCrashed("worker startup timed out".into()))
            }
            // 线程已自葬（funnel 已翻转 dead 并归还名额），无需回补。
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(SpawnError::EntryCrashed(
                "worker exited during startup".into(),
            )),
        }
    }

    /// 回执 Err（装载失败）：置死 + 归还名额（与线程 funnel 同款 guarded swap）。
    fn mark_spawn_failed(&self, id: u64, env_: ErrorEnvelope) {
        let core = {
            let workers = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            workers.get(&id).map(|e| e.core.clone())
        };
        let Some(core) = core else { return };
        {
            let mut slot = core.death.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_none() {
                *slot = Some(env_);
            }
        }
        if !core.dead.swap(true, Ordering::SeqCst) {
            self.live.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// 投递工单。门禁序：dead → Dead / busy → Busy / 消息超限（heap 50% 前置闸：
    /// min(max_message_bytes, 生效堆/2)）→ Overweight / slab 满 → Overweight
    /// （spec：slab 满与消息超限同归 overweight 语义）。
    /// busy 先置位再入队（杜绝「worker 先清位、post 后置位」的丢位竞态）。
    pub fn post(
        &self,
        id: u64,
        payload: WorkPayload,
        budget: Option<Duration>,
    ) -> Result<PostTicket, PostError> {
        let workers = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        let core = &workers.get(&id).ok_or(PostError::Unknown)?.core;
        if core.dead.load(Ordering::SeqCst) {
            return Err(PostError::Dead(dead_error(core)));
        }
        // busy 门禁原语级成立（评审 R1）：CAS false→true，输家即 Busy——「处理中
        // 再 post → Busy」不依赖任何 check-then-act 窗口。
        if core
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(PostError::Busy);
        }
        // heap 50% 前置闸（v0.1.150 P1a，spec §5.1）：判定阈值 =
        // min(max_message_bytes, 生效堆/2)——消息先于 handler 在堆上爬高，投递口
        // 前置拦掉一半堆量级；None 限额 → 仅 max_message_bytes。生产缺省
        // 256MiB/128MiB 下 min 后仍是 128MiB，行为零漂移。
        let msg_cap = match core.heap.load(Ordering::SeqCst) {
            usize::MAX => self.limits.max_message_bytes,
            h => self.limits.max_message_bytes.min(h as u64 / 2),
        };
        let len = payload_len(&payload);
        if len > msg_cap {
            core.busy.store(false, Ordering::SeqCst);
            return Err(PostError::Overweight(env(
                ErrorKind::Overweight,
                format!("worker message overweight (got={len}, limit={msg_cap})"),
            )));
        }
        let seq = core.slab.post(&payload).map_err(|b| {
            core.busy.store(false, Ordering::SeqCst);
            PostError::Overweight(env(
                ErrorKind::Overweight,
                format!("worker slab over budget (got={}, limit={})", b.got, b.limit),
            ))
        })?;
        *core.last_active.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        if core
            .tx
            .send(Inbound::Msg {
                seq,
                json: payload.json,
                bytes: payload.bytes,
                budget: budget.unwrap_or(self.limits.budget),
            })
            .is_err()
        {
            // 接收端已 drop = worker 线程已亡而 dead 未及置位（回执竞争窗口）；收殓。
            core.slab.mark_cancel(seq);
            core.busy.store(false, Ordering::SeqCst);
            return Err(PostError::Dead(env(
                ErrorKind::Terminated,
                "worker terminated",
            )));
        }
        Ok(PostTicket {
            inner: Some((core.slab.clone(), seq)),
        })
    }

    /// 取结果接收 ticket（worker 死亡 → Dead）。
    pub fn recv(&self, id: u64) -> Result<RecvTicket, PostError> {
        let workers = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        let core = &workers.get(&id).ok_or(PostError::Unknown)?.core;
        if core.dead.load(Ordering::SeqCst) {
            return Err(PostError::Dead(dead_error(core)));
        }
        Ok(RecvTicket {
            recv: core.recv.clone(),
            death: core.death.clone(),
        })
    }

    /// 停掉一个 worker（幂等）：填死亡信封（first-writer-wins）+ 置 dead +
    /// 归还名额 + 投 Die 唤醒停靠。**不 join**（join 收口在 shutdown_join）。
    pub fn terminate(&self, id: u64) {
        let core = {
            let workers = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            workers.get(&id).map(|e| e.core.clone())
        };
        let Some(core) = core else { return };
        self.terminate_core(&core);
    }

    fn terminate_core(&self, core: &Arc<WorkerCore>) {
        {
            let mut slot = core.death.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_none() {
                *slot = Some(env(ErrorKind::Terminated, "worker terminated"));
            }
        }
        if !core.dead.swap(true, Ordering::SeqCst) {
            self.live.fetch_sub(1, Ordering::SeqCst);
        }
        // 忙者即时收敛（终审#4）：跨线程 terminate 在跑 isolate——pdfium 等全局堆
        // 状态不得等到预算边界（缺省 30s）才收敛，且名额已先行归还。worker 线程的
        // 既死亡 funnel（dispatch 中止 → 1s 有界兜底轮 → broadcast/close）天然接住
        // 后续收敛。空闲者无在跑脚本，维持 Die 唤醒路径。
        // 句柄在锁内取用：与 worker 退出路径的清槽（IsolateGate，先于 isolate 析构，
        // 含 unwind）互斥——绝不打在已析构 isolate 上（KillSwitch Drop 清槽同理由）。
        if core.busy.load(Ordering::SeqCst) {
            let slot = core.isolate.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(h) = slot.as_ref() {
                h.terminate_execution();
            }
        }
        let _ = core.tx.send(Inbound::Die);
    }

    /// 退役空闲超 `idle_ttl` 的非忙 worker（与 worker 自身 inbound timeout 自尽
    /// 幂等——谁先到谁做，double-terminate 无害）。
    pub fn sweep_idle(&self) {
        let now = Instant::now();
        let victims: Vec<Arc<WorkerCore>> = {
            let workers = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            workers
                .values()
                .filter(|e| {
                    let c = &e.core;
                    !c.dead.load(Ordering::SeqCst)
                        && !c.busy.load(Ordering::SeqCst)
                        && now.duration_since(
                            *c.last_active.lock().unwrap_or_else(|e| e.into_inner()),
                        ) > self.limits.idle_ttl
                })
                .map(|e| e.core.clone())
                .collect()
        };
        for c in victims {
            self.terminate_core(&c);
        }
    }

    /// 换代清扫：generation < 目标值的 worker——空闲即 terminate；忙者标记
    /// 「消息边界 terminate」（dispatch 回到边界自葬）。
    /// 参数名避开 edition 2024 保留字 `gen`。
    pub fn sweep_generation(&self, target_gen: u64) {
        let (idle, busy): (Vec<Arc<WorkerCore>>, Vec<Arc<WorkerCore>>) = {
            let workers = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            workers
                .values()
                .filter(|e| e.core.generation < target_gen && !e.core.dead.load(Ordering::SeqCst))
                .map(|e| e.core.clone())
                .partition(|c| !c.busy.load(Ordering::SeqCst))
        };
        for c in idle {
            self.terminate_core(&c);
        }
        for c in busy {
            c.retire.store(true, Ordering::SeqCst);
        }
    }

    /// 停机（置死 + Die 唤醒），不 join。
    fn shutdown(&self) {
        let cores: Vec<Arc<WorkerCore>> = {
            let workers = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            workers.values().map(|e| e.core.clone()).collect()
        };
        for c in cores {
            if !c.dead.load(Ordering::SeqCst) {
                self.terminate_core(&c);
            }
        }
    }

    /// 停机 + join 全部 worker 线程（测试/卸载收场防泄漏；阻塞调用）。
    pub fn shutdown_join(&self) {
        self.shutdown();
        let handles: Vec<std::thread::JoinHandle<()>> = {
            let mut workers = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            let mut out = Vec::new();
            for e in workers.values_mut() {
                if let Some(h) = e.thread.lock().unwrap_or_else(|p| p.into_inner()).take() {
                    out.push(h);
                }
            }
            out
        };
        for h in handles {
            let _ = h.join();
        }
    }
}

impl Drop for WorkerManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ===== 拉取式结果 ticket（无 waker 轮询退避，Drop = mark_cancel）=====

/// post 的结果句柄：`result(self)` 消费 ticket 返回 future；future 持 (slab Arc, seq)，
/// **future 的 Drop 执行 mark_cancel**（FfiGuard 语义）。ticket 自身 Drop = 弃置守卫
/// （评审 R1）：不调 result() 直接丢弃 → mark_cancel 归还记账——防「completed-never-
/// taken 槽位」滞留字节。双层守卫不冲突：result() 经 inner.take() 拆弹，ticket Drop
/// 随即 no-op；mark_cancel 对已完成/已取走槽位也是无害 no-op。
pub struct PostTicket {
    /// Some((slab, seq)) = 未消费；result() 消费后置 None（Drop 不再取消）。
    inner: Option<(Arc<WorkSlab>, u64)>,
}

impl Drop for PostTicket {
    fn drop(&mut self) {
        if let Some((slab, seq)) = self.inner.take() {
            slab.mark_cancel(seq);
        }
    }
}

impl std::fmt::Debug for PostTicket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostTicket")
            .field("seq", &self.inner.as_ref().map(|(_, seq)| seq))
            .finish()
    }
}

struct PostGuard {
    slab: Arc<WorkSlab>,
    seq: u64,
}

impl Drop for PostGuard {
    fn drop(&mut self) {
        self.slab.mark_cancel(self.seq);
    }
}

impl PostTicket {
    pub fn result(mut self) -> impl Future<Output = Result<Reply, ErrorEnvelope>> {
        let (slab, seq) = self
            .inner
            .take()
            .expect("PostTicket::result on consumed ticket");
        let guard = PostGuard { slab, seq };
        async move {
            let mut polls: u32 = 0;
            loop {
                if let Some(r) = guard.slab.take(guard.seq) {
                    return r;
                }
                polls += 1;
                if polls <= TICKET_SPIN_BUDGET {
                    tokio::task::yield_now().await;
                } else {
                    tokio::time::sleep(TICKET_BACKOFF).await;
                }
            }
        }
    }
}

/// recv 的句柄：`next(self)` 消费返回 future；先排空缓冲，缓冲空且 worker 已死
/// → Err(死亡信封)。future Drop 无需动作（缓冲非工单，无取消记账）。
pub struct RecvTicket {
    recv: Arc<RecvBuffer>,
    death: Arc<Mutex<Option<ErrorEnvelope>>>,
}

impl RecvTicket {
    /// 签名按 brief 保持 `-> impl Future`（async fn 是其等价形式；与
    /// PostTicket::result 保持同形——返回值都是无 waker 轮询退避 future）。
    #[allow(clippy::manual_async_fn)]
    pub fn next(self) -> impl Future<Output = Result<Reply, ErrorEnvelope>> {
        async move {
            let mut polls: u32 = 0;
            loop {
                if let Some(r) = self.recv.take() {
                    return Ok(r);
                }
                if self.recv.is_closed() {
                    return Err(self
                        .death
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone()
                        .unwrap_or_else(|| env(ErrorKind::Terminated, "worker terminated")));
                }
                polls += 1;
                if polls <= TICKET_SPIN_BUDGET {
                    tokio::task::yield_now().await;
                } else {
                    tokio::time::sleep(TICKET_BACKOFF).await;
                }
            }
        }
    }
}

// ===== worker 线程体 =====

/// 契约钉：manager 与两侧 ticket 必须跨线程可用（brief 断言 WorkerManager Send+Sync；
/// ticket futures 由 Task 3 的 op await 持有）。
#[allow(dead_code)]
fn _assert_worker_plane_send_sync() {
    fn check<T: Send + Sync>() {}
    check::<WorkerManager>();
    check::<PostTicket>();
    check::<RecvTicket>();
}

fn env(kind: ErrorKind, message: impl Into<String>) -> ErrorEnvelope {
    ErrorEnvelope {
        kind,
        message: message.into(),
        data: None,
    }
}

/// 死亡信封快照（funnel 已填则取真值；否则用 fallback——调用方语境）。
fn dead_error(core: &WorkerCore) -> ErrorEnvelope {
    core.death
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_else(|| env(ErrorKind::Terminated, "worker terminated"))
}

/// 死亡收殓（一次性）：信封 first-writer-wins → dead 翻转侧归还名额 →
/// broadcast slab 在途条目 + recv.close（finalized 闸保证只跑一遍）。
fn finalize_death(core: &Arc<WorkerCore>, live: &AtomicUsize, env_: ErrorEnvelope) {
    {
        let mut slot = core.death.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(env_);
        }
    }
    if !core.dead.swap(true, Ordering::SeqCst) {
        live.fetch_sub(1, Ordering::SeqCst);
    }
    // 退出路径契约（评审 R1）：busy 一律还原 false（dead 门禁先行，此处为语义完备）。
    core.busy.store(false, Ordering::SeqCst);
    if !core.finalized.swap(true, Ordering::SeqCst) {
        let snapshot = dead_error(core);
        core.slab.broadcast_dead(snapshot);
        core.recv.close();
    }
}

/// panic payload → 可读消息。
fn panic_msg(p: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".into()
    }
}

/// 线程入口：整个 block_on 包 catch_unwind（AssertUnwindSafe）——panic → 广播死亡
/// （kind=crashed）+ 释放名额，**绝不补员**。参数 8 个为线程闭包捕获面，不收编结构体。
#[allow(clippy::too_many_arguments)]
fn worker_thread(
    make: BridgeMake,
    limits: WorkLimits,
    entry: PathBuf,
    heap_limit: Option<usize>,
    core: Arc<WorkerCore>,
    rx: tokio::sync::mpsc::UnboundedReceiver<Inbound>,
    report: std::sync::mpsc::SyncSender<Result<(), String>>,
    live: Arc<AtomicUsize>,
) {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("worker tokio rt");
        tokio_rt.block_on(worker_main(
            make,
            limits,
            entry,
            heap_limit,
            core.clone(),
            rx,
            report,
        ))
    }));
    match outcome {
        Ok(env_) => finalize_death(&core, &live, env_),
        Err(p) => finalize_death(
            &core,
            &live,
            env(
                ErrorKind::Crashed,
                format!("worker panicked: {}", panic_msg(&*p)),
            ),
        ),
    }
}

/// 看门狗 terminate 后的兜底轮（有界 1s）：未排空的 isolate 析构有 SIGSEGV 前科，
/// 被终止的 isolate 也不保证 event loop 能返回——超时即放弃（runtime 反正丢弃）。
async fn drain_after_kill(rt: &mut JsRuntime) {
    let _ = tokio::time::timeout(
        DRAIN_WINDOW,
        rt.run_event_loop(PollEventLoopOptions::default()),
    )
    .await;
}

/// worker 主体：所有死亡路径收敛为返回死亡信封（线程尾 funnel 统一收殓）。
#[allow(clippy::too_many_lines)]
async fn worker_main(
    make: BridgeMake,
    limits: WorkLimits,
    entry: PathBuf,
    heap_limit: Option<usize>,
    core: Arc<WorkerCore>,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<Inbound>,
    report: std::sync::mpsc::SyncSender<Result<(), String>>,
) -> ErrorEnvelope {
    // 0) base_dir 锚（v0.1.150 P1a T5，评审 R1 Minor#1）：显式报错而非静默空
    // PathBuf（None 仅在 entry 为根/空路径时出现；resolve_worker_entry 产物是
    // canonicalize 过的文件路径，正常不可达——显式信封守住「空锚当合法」）。
    let Some(base_dir) = entry.parent().map(Path::to_path_buf) else {
        return env(
            ErrorKind::Crashed,
            format!("worker entry has no parent directory: {}", entry.display()),
        );
    };
    // 1) 共享状态：线程内 make 出 Bridge → stable() → 即刻 drop Bridge。
    let stable = { (make)().stable() };
    // 2) isolate：堆限额 spawn(None) 显式参 → limits.default_heap → stable 缺省。
    let heap = heap_limit.or(limits.default_heap).or(stable.js_heap_limit);
    // 回写 spawn 侧 core.heap：post 50% 闸与 isolate 实际限额同源（否则稳定缺省
    // 回落只见于本函数，闸静默放宽——见 WorkerCore.heap 注释）。
    core.heap
        .store(heap.unwrap_or(usize::MAX), Ordering::SeqCst);
    let mut rt = super::runtime::spawn_runtime(&stable, false, heap);
    // 声明在 rt 之后 → 逆序 drop 时先清 manager 侧句柄再析构 isolate（终审#4）。
    let _isolate_gate = IsolateGate(&core);
    let kill = {
        let mut slot = core.kill.lock().unwrap_or_else(|e| e.into_inner());
        slot.take().expect("worker kill present exactly once")
    };
    let handle = rt.v8_isolate().thread_safe_handle();
    {
        let mut slot = core.isolate.lock().unwrap_or_else(|e| e.into_inner());
        *slot = Some(handle.clone());
    }

    // 3) boot（stable.boot Some → boot_runtime，BOOT_TIMEOUT 自臂）。
    if let Some(spec) = stable.boot.clone() {
        kill.arm(handle.clone(), super::runtime::BOOT_TIMEOUT);
        let result = super::runtime::boot_runtime(&mut rt, &spec).await;
        let fired = kill.disarm();
        if fired {
            drain_after_kill(&mut rt).await;
            return env(ErrorKind::Budget, "worker boot exceeded 2s watchdog");
        }
        if super::runtime::heap_guard_fired(&rt) {
            drain_after_kill(&mut rt).await;
            return env(ErrorKind::Oom, "worker boot fired js heap limit");
        }
        if let Err(e) = result {
            drain_after_kill(&mut rt).await;
            return env(ErrorKind::Crashed, format!("worker boot: {e}"));
        }
    }

    // 4) entry 装载（run_task 范式：cached_transpile + versioned_specifier + side module；
    // 装载期 KillSwitch 自臂 limits.budget——评审 A/C4 创建期同臂）。worker 侧 JS 胶水
    // （__ojWorkerDispatch / postMessage / __ojWorker）随 bridge_ext 的 bootstrap.js
    // 就位（spawn_runtime 对 worker runtime 同样注册 bridge_ext），无需自嵌 driver。
    let src = match transpile::cached_transpile(&entry) {
        Ok(s) => s,
        Err(e) => {
            drain_after_kill(&mut rt).await;
            let msg = format!("worker entry compile: {e}");
            let _ = report.send(Err(msg.clone()));
            return env(ErrorKind::Crashed, msg);
        }
    };
    let spec = match versioned_specifier(&entry) {
        Ok(s) => s,
        Err(e) => {
            drain_after_kill(&mut rt).await;
            let msg = format!("worker entry spec: {e}");
            let _ = report.send(Err(msg.clone()));
            return env(ErrorKind::Crashed, msg);
        }
    };
    kill.arm(handle.clone(), limits.budget);
    let loaded: Result<(), deno_core::error::CoreError> = async {
        let id = rt
            .load_side_es_module_from_code(&spec, format!("{src}\n"))
            .await?;
        let eval = rt.mod_evaluate(id);
        rt.run_event_loop(PollEventLoopOptions::default()).await?;
        eval.await?;
        Ok(())
    }
    .await;
    let fired = kill.disarm();
    if fired {
        drain_after_kill(&mut rt).await;
        let msg = format!("worker entry load exceeded budget ({:?})", limits.budget);
        let _ = report.send(Err(msg.clone()));
        return env(ErrorKind::Budget, msg);
    }
    if super::runtime::heap_guard_fired(&rt) {
        drain_after_kill(&mut rt).await;
        let msg = "worker entry load fired js heap limit";
        let _ = report.send(Err(msg.into()));
        return env(ErrorKind::Oom, msg);
    }
    if let Err(e) = loaded {
        drain_after_kill(&mut rt).await;
        let msg = format!("worker entry load: {e}");
        let _ = report.send(Err(msg.clone()));
        return env(ErrorKind::Crashed, msg);
    }
    // spawn 调用者已放弃（超时/丢弃）→ 不再上岗。
    if report.send(Ok(())).is_err() {
        drain_after_kill(&mut rt).await;
        return env(
            ErrorKind::Terminated,
            "worker startup abandoned (spawn caller gone)",
        );
    }

    // 6) worker 运行期面注入（op 通道的数据面，v0.1.149 P0 裁决 1）：slab/recv
    // 句柄 + inbox + 首条路由位。worker 线程与 runtime 同线程，RefCell 足够。
    {
        let st = rt.op_state();
        st.borrow_mut().put(WorkerRt {
            slab: core.slab.clone(),
            recv: core.recv.clone(),
            inbox: HashMap::new(),
            replied: std::collections::HashSet::new(),
            cur_seq: None,
            // 回包方向 overweight 闸（终审#2）：max_message_bytes 语义双向（WorkCfg
            // 注释已如此声明），worker isolate 需要自己的入口口径。
            max_message_bytes: limits.max_message_bytes,
            // 嵌套 spawn 的 spec 锚 = 本 worker entry 目录（v0.1.150 T5，裁决 2；
            // 入口处已显式校验 Some，此处 unwrap 语义安全）。
            base_dir,
        });
    }

    // 7) 消息循环：停靠 = tokio mpsc recv（C5 合规）；空闲 TTL 超时自尽。
    // 投递 = 载荷入 inbox + __ojWorkerDispatch(seq)（胶水经 op_worker_msg_take 取走、
    // op_work_reply 路由回包、op_work_done_boundary 兜底无回包/handler 错）。
    // 所有出口 break 出循环收敛到循环后的 1s 有界兜底轮再 drop runtime
    //（SIGSEGV 纪律：budget/oom/crashed/terminated 四条死亡路径同待遇）。
    let death = loop {
        if core.retire.load(Ordering::SeqCst) {
            break env(ErrorKind::Terminated, "worker retired at generation sweep");
        }
        let msg = match tokio::time::timeout(limits.idle_ttl, rx.recv()).await {
            Ok(Some(m)) => m,
            Ok(None) => break env(ErrorKind::Terminated, "worker inbound channel closed"),
            Err(_) => break env(ErrorKind::Terminated, "worker idle ttl expired"),
        };
        let Inbound::Msg {
            seq,
            json,
            bytes,
            budget,
        } = msg
        else {
            break env(ErrorKind::Terminated, "worker terminated");
        };
        // terminate 先到（死在队列里）→ 跳过 dispatch，等 Die 到站收殓。
        if core.dead.load(Ordering::SeqCst) {
            continue;
        }
        *core.last_active.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        {
            let st = rt.op_state();
            let mut opst = st.borrow_mut();
            let w = opst.borrow_mut::<WorkerRt>();
            w.inbox.insert(seq, WorkPayload { json, bytes });
            w.cur_seq = Some(seq);
        }
        kill.arm(handle.clone(), budget);
        // 内层 catch_unwind（终审#6，spec §5.1「一切 terminate/OOM/panic 丢弃路径先跑
        // 有界兜底轮」）：包住 dispatch 全程——execute_script 同步段 + run_event_loop
        // 异步轮询期（future 由外层 block_on poll，panic 在 CatchUnwind 的 poll 内被截）。
        // panic → 先对 rt 跑 1s 有界兜底轮再丢弃 runtime，而非 unwind 中裸 drop
        // JsRuntime；外层 catch_unwind（worker_thread）降级为最后防线（dispatch 之外：
        // boot / entry 装载 / 消息循环自身的非预期 panic）。
        // Rust panic 无法从 JS dispatch 内触达（ops 一律以 Result 收敛，serde_v8 失败
        // 也是 Err）——本防线因此无独立触发测试，覆盖面以此注释为准。
        let dispatched: Result<Result<(), deno_core::error::CoreError>, String> =
            std::panic::AssertUnwindSafe(async {
                rt.execute_script(MSG_SCRIPT, format!("globalThis.__ojWorkerDispatch({seq});"))?;
                rt.run_event_loop(PollEventLoopOptions::default()).await?;
                Ok(())
            })
            .catch_unwind()
            .await
            .map_err(|p| format!("worker dispatch panicked: {}", panic_msg(&*p)));
        if let Err(msg) = dispatched {
            drain_after_kill(&mut rt).await;
            break env(ErrorKind::Crashed, msg);
        }
        let dispatched = dispatched.unwrap();
        let fired = kill.disarm();
        if fired {
            break env(
                ErrorKind::Budget,
                format!("worker {} message budget exceeded (seq={seq})", core.id),
            );
        }
        if super::runtime::heap_guard_fired(&rt) {
            break env(
                ErrorKind::Oom,
                format!("worker {} js heap limit fired (seq={seq})", core.id),
            );
        }
        if let Err(e) = dispatched {
            break env(
                ErrorKind::Crashed,
                format!("worker {} dispatch failed (seq={seq}): {e}", core.id),
            );
        }
        if core.dead.load(Ordering::SeqCst) {
            // dispatch 期间被 terminate：工单结果以死亡信封为准（complete 覆写，
            // 与 Task 2 边界序等价——死亡优先于回包/handler 兜底）。
            core.slab.complete(seq, Err(dead_error(&core)));
        }
        core.busy.store(false, Ordering::SeqCst);
        *core.last_active.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    };
    drain_after_kill(&mut rt).await;
    death
}

// ===== JS 面 ops（v0.1.149 P0 Task 3）：op 通道换装 =====
//
// 主 isolate（业务面）：op_work_new / op_work_post / op_work_recv / op_work_terminate。
// worker isolate（投递面）：op_worker_msg_take / op_work_reply / op_work_done_boundary。
// 路由判定权在 op_work_reply（首条 → slab.complete，后续 → recv.push，裁决 1）；
// 边界兜底（无回包 / handler 抛错）在 op_work_done_boundary，一律返回错误信封
// Value 而非抛（胶水按 ok 分流 reject，kind 不改名）。

/// 单 worker isolate 最小堆限额（32MiB）：低于它连 boot 都难存活。显式
/// heapLimitBytes 低于下限同步拒（文案冻结，进 api-manual）。
pub const WORKER_HEAP_MIN: usize = 32 * 1024 * 1024;

/// 主 isolate 的 JS Worker 句柄表（per-runtime，bridge_ext state 闭包注入空表）：
/// js_handle → (worker_id, 缺省单笔预算 ms)。句柄自增分配，与 worker_id 解耦
/// （不向 JS 泄漏 manager 内部计数）。条目保留至 worker 死亡后下一次 `new Worker`
/// （op_work_new 按 manager dead 门禁 reap，见该处注释）——terminate 后不立即删
/// 是终审 Minor#5 语义：同句柄后续 post/recv 经 manager dead 门禁落 kind=terminated
/// （worker 并非 crashed）。
#[derive(Default)]
pub struct WorkerHandles {
    next: u32,
    map: HashMap<u32, (u64, Option<u64>)>,
}

/// worker isolate 的运行期面（worker_thread 在 entry 装载成功后 put 进 OpState；
/// worker 循环 dispatch 前写 inbox/cur_seq）。路由数据面：slab/recv 直接句柄。
struct WorkerRt {
    slab: Arc<WorkSlab>,
    recv: Arc<RecvBuffer>,
    /// seq → 待投递载荷（op_worker_msg_take 取走）。
    inbox: HashMap<u64, WorkPayload>,
    /// 已走过首条路由的 seq（op_work_reply 维护；dispatch 期至多一个在途）。
    replied: std::collections::HashSet<u64>,
    cur_seq: Option<u64>,
    /// 单条消息（载荷或回包）字节上限（WorkLimits.max_message_bytes 注入）。
    max_message_bytes: u64,
    /// 本 worker entry 自身目录（v0.1.150 P1a T5）：worker isolate 内嵌套
    /// `new Worker` 的 base_dir 锚——spawn 时已知 entry 路径，随运行期面注入。
    base_dir: PathBuf,
}

/// op_worker_msg_take 的返回形状（bytes 经 ToJsBuffer 序列化为 Uint8Array——
/// serde_v8 无 `Bytes` 命名类型，`ToJsBuffer` 即 deno_core 再导出的结构体内嵌
/// buffer 序列化机制，单 op 返回 {message, bytes}）。
#[derive(serde::Serialize)]
struct WorkerMsgTake {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes: Option<ToJsBuffer>,
}

fn take_err(msg: &str) -> WorkerMsgTake {
    WorkerMsgTake {
        ok: false,
        error: Some(env(ErrorKind::Crashed, msg).to_js()),
        message: None,
        bytes: None,
    }
}

/// op_work_post / op_work_recv 的返回形状：ok=true → reply；false → error 信封。
#[derive(serde::Serialize)]
struct WorkOpResult {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply: Option<ReplyMsg>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Value>,
}

#[derive(serde::Serialize)]
struct ReplyMsg {
    message: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes: Option<ToJsBuffer>,
}

impl WorkOpResult {
    fn ok(reply: Reply) -> Self {
        Self {
            ok: true,
            reply: Some(ReplyMsg {
                message: reply.json,
                bytes: reply.bytes.map(ToJsBuffer::from),
            }),
            error: None,
        }
    }
    fn err(envelope: ErrorEnvelope) -> Self {
        Self {
            ok: false,
            reply: None,
            error: Some(envelope.to_js()),
        }
    }
}

/// op_work_reply 的返回：ok=true = 已路由；false → error 信封（胶水 reject）。
#[derive(serde::Serialize)]
struct ReplyAck {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Value>,
}

fn ack_err(envelope: ErrorEnvelope) -> ReplyAck {
    ReplyAck {
        ok: false,
        error: Some(envelope.to_js()),
    }
}

/// PostError → 信封：Busy/Unknown 为门禁类；Dead/Overweight 自带完整信封。
fn post_error_envelope(e: PostError) -> ErrorEnvelope {
    match e {
        PostError::Busy => env(ErrorKind::Busy, "worker busy"),
        PostError::Unknown => env(ErrorKind::Crashed, "unknown worker"),
        PostError::Dead(e) | PostError::Overweight(e) => e,
    }
}

/// 句柄 → (manager, worker_id, 缺省预算)。主 isolate 侧三 op 共用的取数口。
fn work_handle(
    state: &Rc<RefCell<OpState>>,
    handle: i64,
) -> Result<(Arc<WorkerManager>, u64, Option<Duration>), ErrorEnvelope> {
    let s = state.borrow();
    let stable = s.borrow::<Arc<StableState>>();
    let mgr = stable
        .work
        .clone()
        .ok_or_else(|| env(ErrorKind::Crashed, "worker plane not configured"))?;
    let wh = s.borrow::<RefCell<WorkerHandles>>();
    let (wid, budget_ms) = wh
        .borrow()
        .map
        .get(&((handle.clamp(0, u32::MAX as i64)) as u32))
        .copied()
        .ok_or_else(|| env(ErrorKind::Crashed, "unknown worker handle"))?;
    Ok((mgr, wid, budget_ms.map(Duration::from_millis)))
}

/// base_dir 解析链（v0.1.150 P1a T5 起三锚，先到先得）：
/// ① worker isolate（嵌套 spawn）：锚 = 本 worker entry 自身目录（spawn 时已知，
///    随 WorkerRt 注入）——P0 的「worker spec requires module context」报错就此退役，
///    嵌套 worker 与外层同一 manager（StableState.work 烘焙链），配额天然共享；
/// ② 任务 / exec 脚本等无模块上下文的 driver：锚 = 入口文件自身目录（run_task /
///    exec run_script 注入 ReqState.base_dir）；
/// ③ 模块 handler：ReqState.module（run_module 注入的模块名）反向查装配快照的
///    modules 表——键即模块目录绝对路径（既有语义，不发明新目录概念）。
/// `import.meta.url` 不可用：handler 经 `__ojRun`（classic direct eval）执行，
/// 非模块上下文；ModuleCtx 自身不携带目录，RequestInfo 亦无。
fn module_base_dir(state: &OpState) -> Result<PathBuf, JsErrorBox> {
    if let Some(w) = state.try_borrow::<WorkerRt>() {
        return Ok(w.base_dir.clone());
    }
    let rs = state.borrow::<ReqState>();
    if let Some(d) = &rs.base_dir {
        return Ok(d.clone());
    }
    let name = rs.module.clone().ok_or_else(|| {
        JsErrorBox::generic(
            "worker spec requires a directory anchor (module handler, task, or script path)",
        )
    })?;
    let asm = rs
        .assembly
        .clone()
        .ok_or_else(|| JsErrorBox::generic("worker spec: no assembly snapshot"))?;
    asm.modules
        .iter()
        .find(|(_, ctx)| ctx.name == name)
        .map(|(dir, _)| PathBuf::from(dir))
        .ok_or_else(|| {
            JsErrorBox::generic(format!(
                "worker spec: module '{name}' not found in assembly"
            ))
        })
}

/// `new Worker(spec, opts?)`：堆限额链（显式值 ≥ 32MiB，缺省 = stable.js_heap_limit，
/// 256MiB 生产缺省——显式值可高于缺省、不得低于下限）→ base_dir 三锚解析
/// （[`module_base_dir`]：worker entry 目录 / 任务·脚本目录 / 模块目录反查）→ spec 解析
/// （无扩展名 .ts 优先 .js；带扩展名逐字）→ spawn。同步阻塞至 entry 装载回执
/// （spawn 失败同步可见：EntryNotFound / EntryCrashed / 限额满）。
#[op2]
#[serde]
pub fn op_work_new(
    state: &mut OpState,
    #[string] spec: String,
    #[serde] opts: serde_json::Value,
) -> Result<serde_json::Value, JsErrorBox> {
    let stable = state.borrow::<Arc<StableState>>().clone();
    let Some(mgr) = stable.work.clone() else {
        return Err(JsErrorBox::generic("worker plane not configured"));
    };
    let heap = match opts.get("heapLimitBytes") {
        None | Some(Value::Null) => stable.js_heap_limit,
        Some(Value::Number(n)) => {
            let v = n.as_u64().ok_or_else(|| {
                JsErrorBox::generic("worker heapLimitBytes must be a non-negative integer")
            })?;
            Some(v as usize)
        }
        Some(_) => {
            return Err(JsErrorBox::generic(
                "worker heapLimitBytes must be a number",
            ));
        }
    };
    // 下限闸覆盖两条链（评审 R2 Minor）：显式值与缺省 stable.js_heap_limit 同守
    // 32MiB——装配侧配了低于下限的缺省值同样拒绝（文案同一冻结字面）。
    if let Some(h) = heap
        && h < WORKER_HEAP_MIN
    {
        return Err(JsErrorBox::generic(
            "worker heapLimitBytes below minimum (32MiB)",
        ));
    }
    // 0 与 task 平面 extract_budget_ms 同口径：视为未声明，回落 manager 缺省预算，
    // 不武装 0ms 看门狗把首跑立即打死。
    let budget_ms = match opts.get("budgetMs") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => match n.as_u64() {
            Some(0) => None,
            Some(ms) => Some(ms),
            None => {
                return Err(JsErrorBox::generic(
                    "worker budgetMs must be a non-negative integer",
                ));
            }
        },
        Some(_) => return Err(JsErrorBox::generic("worker budgetMs must be a number")),
    };
    let base_dir = module_base_dir(state)?;
    let entry =
        super::module_loader::resolve_worker_entry(stable.loader.as_deref(), &base_dir, &spec)
            .map_err(JsErrorBox::generic)?;
    let worker_id = mgr
        .spawn(&entry, heap)
        .map_err(|e| JsErrorBox::generic(e.to_string()))?;
    let wh = state.borrow_mut::<RefCell<WorkerHandles>>();
    let mut wh = wh.borrow_mut();
    // Reap 死 worker 条目（terminate / 看门狗 / OOM / idle 清扫各路死亡）：runtime
    // 池化跨请求复用，只增不减无界累积（v0.1.154 审查 important#1）。Minor#5 语义
    // 不变——reap 只发生在新生成句柄时，terminate 到 reap 之间同句柄 post/recv
    // 仍经 manager dead 门禁落 kind=terminated。
    wh.map.retain(|_, (wid, _)| !mgr.is_dead(*wid));
    let h = wh.next;
    wh.next += 1;
    wh.map.insert(h, (worker_id, budget_ms));
    Ok(serde_json::json!({ "id": h }))
}

/// `w.post(msg, opts?)`：门禁与 slab 记账同步（mgr.post），结果经 PostTicket
/// future 拉取。返回 {ok,reply}/{ok:false,error}——错误信封由胶水 reject（kind
/// 不改名），本 op 自身不抛。bytes 为空 buffer → None（载荷无附件）。
/// T2 遗留登记（裁决 7）：循环引用对象在 serde_v8 反序列化层即失败，本 Rust 路径
/// 不可达——bootstrap 胶水 post() 捕获该通道异常并显式映射 kind=crashed 信封
/// （message 注明 `message not serializable (circular?)`）。
#[op2]
#[serde]
pub async fn op_work_post(
    state: Rc<RefCell<OpState>>,
    #[number] handle: i64,
    #[serde] msg: serde_json::Value,
    #[buffer] bytes: JsBuffer,
    #[bigint] budget_ms: Option<i64>,
) -> WorkOpResult {
    let (mgr, wid, budget) = match work_handle(&state, handle) {
        Ok(v) => v,
        Err(e) => return WorkOpResult::err(e),
    };
    // per-post budgetMs（终审#1）：post opts 覆盖句柄表的构造期预算。非法值（负数/
    // 溢出）按缺省处理——本 op 不抛的既有口径，与 new Worker 的显式校验不同面。
    let per_post = budget_ms
        .and_then(|ms| u64::try_from(ms).ok())
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis);
    let payload = WorkPayload {
        json: msg,
        bytes: (!bytes.is_empty()).then(|| bytes.to_vec()),
    };
    match mgr.post(wid, payload, per_post.or(budget)) {
        Err(e) => WorkOpResult::err(post_error_envelope(e)),
        Ok(t) => match t.result().await {
            Ok(reply) => WorkOpResult::ok(reply),
            Err(e) => WorkOpResult::err(e),
        },
    }
}

/// `w.recv()`：取结果接收 ticket（后续回包队列）；worker 死亡 → 死亡信封 reject。
#[op2]
#[serde]
pub async fn op_work_recv(state: Rc<RefCell<OpState>>, #[number] handle: i64) -> WorkOpResult {
    let (mgr, wid, _) = match work_handle(&state, handle) {
        Ok(v) => v,
        Err(e) => return WorkOpResult::err(e),
    };
    match mgr.recv(wid) {
        Err(e) => WorkOpResult::err(post_error_envelope(e)),
        Ok(t) => match t.next().await {
            Ok(reply) => WorkOpResult::ok(reply),
            Err(e) => WorkOpResult::err(e),
        },
    }
}

/// `w.terminate()`：幂等停worker（死亡信封 + 置 dead + 归还名额 + 忙者即时
/// terminate + Die 唤醒）。句柄条目**保留**不删（终审 Minor#5）：terminate 后同
/// 句柄 post/recv 查到 worker_id → manager dead 门禁 → Dead(死亡信封
/// kind=terminated)。此前删表使后续调用落 kind=crashed "unknown worker handle"，
/// 语义错（worker 并非 crashed）。
#[op2(fast)]
pub fn op_work_terminate(state: &mut OpState, #[number] handle: i64) {
    let stable = state.borrow::<Arc<StableState>>().clone();
    let wh = state.borrow_mut::<RefCell<WorkerHandles>>();
    let wh = wh.borrow_mut();
    if let Some((wid, _)) = wh.map.get(&((handle.clamp(0, u32::MAX as i64)) as u32))
        && let Some(mgr) = stable.work.as_ref()
    {
        mgr.terminate(*wid);
    }
}

/// worker 投递口：worker 循环 dispatch 前已把 WorkPayload 入 inbox；此处取出并以
/// {message, bytes} 交 dispatch 胶水（bytes 经 ToJsBuffer → Uint8Array）。
#[op2]
#[serde]
pub fn op_worker_msg_take(state: &mut OpState, #[number] seq: i64) -> WorkerMsgTake {
    let Some(w) = state.try_borrow_mut::<WorkerRt>() else {
        return take_err("worker message take outside worker isolate");
    };
    // 全宽转换（与 op_work_reply 的 as_u64 同口径，不留钳窄）。
    let Ok(seq) = u64::try_from(seq) else {
        return take_err("worker message seq must be a non-negative integer");
    };
    match w.inbox.remove(&seq) {
        Some(p) => WorkerMsgTake {
            ok: true,
            error: None,
            message: Some(p.json),
            bytes: p.bytes.map(ToJsBuffer::from),
        },
        None => take_err(&format!("worker message seq {seq} not pending")),
    }
}

/// worker 回包口（路由判定权在此，裁决 1）：该 seq 首条 → slab.complete（工单
/// 结果），后续 → recv.push。错误（非 worker isolate / seq 缺失 / recv 超额）→
/// 错误信封 Value（胶水 reject 给业务），不抛。
#[op2]
#[serde]
pub fn op_work_reply(
    state: &mut OpState,
    #[serde] seq: serde_json::Value,
    #[serde] message: serde_json::Value,
    #[buffer] bytes: JsBuffer,
) -> ReplyAck {
    let Some(seq) = seq.as_u64() else {
        return ack_err(env(
            ErrorKind::Handler,
            "postMessage outside worker message handling",
        ));
    };
    let Some(w) = state.try_borrow_mut::<WorkerRt>() else {
        return ack_err(env(
            ErrorKind::Handler,
            "postMessage outside worker message handling",
        ));
    };
    let payload = WorkPayload {
        json: message,
        bytes: (!bytes.is_empty()).then(|| bytes.to_vec()),
    };
    if w.replied.insert(seq) {
        // 回包方向 overweight 闸（终审#2）：首条超限 → 工单以 kind=overweight 完成
        //（调用方 post 落 Err）；ack 仍 ok=true——工单结果已定，不必再激 boundary
        // 的 handler 兜底路径。
        if payload_len(&payload) > w.max_message_bytes {
            w.slab.complete(
                seq,
                Err(env(
                    ErrorKind::Overweight,
                    format!(
                        "worker reply overweight (got={}, limit={})",
                        payload_len(&payload),
                        w.max_message_bytes
                    ),
                )),
            );
            ReplyAck {
                ok: true,
                error: None,
            }
        } else {
            w.slab.complete(seq, Ok(payload));
            ReplyAck {
                ok: true,
                error: None,
            }
        }
    } else if payload_len(&payload) > w.max_message_bytes {
        // 后续回包超限同拒（终审#2）：ack_err 信封给 worker 侧胶水（postMessage 按
        // kind 抛错），不再送入 recv。
        ack_err(env(
            ErrorKind::Overweight,
            format!(
                "worker reply overweight (got={}, limit={})",
                payload_len(&payload),
                w.max_message_bytes
            ),
        ))
    } else {
        match w.recv.push(payload) {
            Ok(()) => ReplyAck {
                ok: true,
                error: None,
            },
            Err(b) => ack_err(env(
                ErrorKind::Overweight,
                format!("worker recv over budget (got={}, limit={})", b.got, b.limit),
            )),
        }
    }
}

/// 消息边界兜底（dispatch 胶水在 onmessage settle 后调用）：无回包或 handler 抛错
/// 时以 kind=handler 信封补完成（first-result-wins：真实回包已写入则不覆写——
/// 评审 R1 语义原样保留）；随后回收本笔 seq 的 replied 位（评审 R2：否则持续
/// 繁忙 worker 的 replied 集随消息数无界增长。boundary 后胶水 finally 已置
/// JS `__ojWorker.seq = null`——任何迟到 postMessage 拿 null 被拒，prune 无
/// 跨消息路由风险）并复位 cur_seq。非 worker isolate / 无在途 seq → no-op。
#[op2]
pub fn op_work_done_boundary(state: &mut OpState, #[string] err: Option<String>) {
    let Some(w) = state.try_borrow_mut::<WorkerRt>() else {
        return;
    };
    boundary_settle(w, err);
}

/// boundary 的可测内核（评审 R2 钉子 `boundary_prunes_replied_slot`）。
fn boundary_settle(w: &mut WorkerRt, err: Option<String>) {
    let Some(seq) = w.cur_seq.take() else {
        return;
    };
    let replied = w.replied.remove(&seq);
    if !replied {
        let msg = err.unwrap_or_else(|| "worker handler returned without postMessage".to_string());
        w.slab
            .complete_if_pending(seq, Err(env(ErrorKind::Handler, msg)));
    }
}

#[cfg(test)]
#[path = "work_pool_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "work_pool_op_tests.rs"]
mod op_tests;

#[cfg(test)]
#[path = "work_pool_extra_tests.rs"]
mod extra_tests;

#[cfg(test)]
#[path = "work_pool_cov2_tests.rs"]
mod cov2_tests;

#[cfg(test)]
#[path = "work_pool_cov3_tests.rs"]
mod cov3_tests;
