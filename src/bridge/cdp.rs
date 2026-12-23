//! CDP 客户端 + Chrome 生命周期管理（REQ-U7a，v0.1.153 P4）。
//!
//! 双通道传输（JSON-RPC 层不感知）：unix 主路径 `--remote-debugging-pipe`（fd3=宿主写
//! 命令、fd4=Chrome 写协议消息；`pre_exec` dup2，父进程死则 Chrome 读到 EOF 自杀）；
//! `port_mode` 或非 unix 走 `--remote-debugging-port=0`（stderr 解析 ws url →
//! tokio-tungstenite）。**帧语义经真 Chrome 冒烟核实**（详见 task-1-report.md）：
//! pipe 上逐条 JSON 文本 + **NUL 分隔**（无长度前缀、非换行）——Chromium
//! `devtools_pipe_handler.cc` ASCIIZ 模式逐字节扫描 0u 分段，两侧对称；WS 通道每条
//! text 帧即完整 JSON，归一化时补 NUL 喂同一 [`FrameBuffer`]。
//!
//! 专属泵线程（worker 线程 Spawn 先例）：own current_thread runtime，进程级单例
//! （[`ChromeManager`] 持），空闲停靠 = tokio mpsc recv（禁 std mpsc 停靠）。读半在
//! 泵 runtime 上以 reader task 泵送（dispatch 直接入 pending 表）；写半由泵循环独占
//! （单写者免锁）。Chrome 进程 `process_group(0)` + 显式 `kill(-pgid, SIGKILL)`
//! （exec.rs kill_tree 同款；kill_on_drop 不覆盖孙进程）。
//!
//! pending 表（FfiGuard 纪律）：awaiter drop = [`PendingGuard`] mark_cancel，条目
//! 即时移除 + id 记取消墓碑 FIFO（cap 1024，迟到响应查墓碑丢弃——v0.1.154 前无应答
//! 条目滞留到实例死亡）；instance 传输死亡 → 该实例全部 pending 落
//! `TargetClosed`（work_pool WorkerCore 死亡 funnel 同款一次性翻转）。
//!
//! 生命周期：每 Chrome 实例一个独立 tab（`Target.createTarget`），完成/失败/取消三路
//! `Target.closeTarget`；断线/崩溃 → 退避重拉（500ms 起 ×2，最多 3 次）→ 熔断
//! [`ChromeError::Launch`]；profile 为 serve 生命周期目录下 per-instance 子目录
//! （并发实例同 user-data-dir 会撞 Chrome ProcessSingleton——真 Chrome 实测），spawn
//! 前 sweep 上次残留。体积闸：evaluate 返回 > 10MiB、printToPDF > 256MiB →
//! [`ChromeError::PayloadOverLimit`]（文案冻结）。

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
// Pipe 腿（unix）独占这两个 trait；Windows 仅走 Port 通道。
#[cfg(unix)]
use std::io::{Read, Write};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use deno_core::{OpState, op2};
use deno_error::JsErrorBox;
use serde_json::{Value, json};

use super::StableState;

// ===== 冻结常量（spec §消息体积闸 / §生命周期）=====

/// evaluate 返回闸（对齐 exec 范式 10MiB）。
const MAX_EVAL_BYTES: u64 = 10 * 1024 * 1024;
/// printToPDF 输出闸（宽额度）。
const MAX_PDF_BYTES: u64 = 256 * 1024 * 1024;
/// 单条在途消息上限：256MiB PDF 解码额度的 base64 膨胀（4/3 ≈ 342MiB）留头。
const IN_FLIGHT_CAP: usize = 384 * 1024 * 1024;
/// 重拉最大尝试（含首次）；指数退避 500ms 起 ×2。
const RELAUNCH_MAX_ATTEMPTS: usize = 3;
const RELAUNCH_BACKOFF: Duration = Duration::from_millis(500);
/// 默认 RPC 往返上限（导航就绪轮询单发用 2s 短限）。
const RPC_DEADLINE: Duration = Duration::from_secs(15);
const PDF_DEADLINE: Duration = Duration::from_secs(60);
const NAV_DEADLINE: Duration = Duration::from_secs(15);

// ===== 错误 / 结果形态 =====

/// CDP 侧统一错误（T2 冻结依赖：`chrome:` 信封前缀由此层文案承载）。
#[derive(Debug, Clone, PartialEq)]
pub enum ChromeError {
    /// 系统候选查找落空（skip 语义与 Err 语义分开：probe → skip，调用 → Err）。
    NoChrome,
    Launch(String),
    Transport(String),
    Timeout,
    PayloadOverLimit {
        got: u64,
        limit: u64,
    },
    TargetClosed,
}

impl std::fmt::Display for ChromeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // 冻结文案（计划 §无 Chrome 的 skip/Err 分离）。
            Self::NoChrome => write!(
                f,
                "chrome: no Chrome/Chromium found (set chrome.path or CHROME_PATH)"
            ),
            Self::Launch(m) => write!(f, "chrome launch: {m}"),
            Self::Transport(m) => write!(f, "chrome transport: {m}"),
            Self::Timeout => write!(f, "chrome: operation timed out"),
            // 冻结文案（计划 §消息体积闸）：n = 闸值 MiB 数。
            Self::PayloadOverLimit { got: _, limit } => {
                write!(f, "chrome: payload exceeds {}MiB limit", limit >> 20)
            }
            Self::TargetClosed => write!(f, "chrome: target closed"),
        }
    }
}

impl std::error::Error for ChromeError {}

/// evaluate 结果：JSON 值 + 异常形态区分（exceptionDetails → exception，值归 Null）。
#[derive(Debug, Clone, PartialEq)]
pub struct EvalOutcome {
    pub value: Value,
    pub exception: Option<String>,
}

// ===== 配置与系统候选查找 =====

/// Chrome 配置（`chrome:` config 段映射，v0.1.153 P4 直接作 serde 形态——单一事实源）。
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(default)]
pub struct ChromeCfg {
    /// 显式可执行文件路径；缺省走 [`find_chrome`] 候选。
    pub path: Option<String>,
    /// 显式附加参数（追加在默认参数之后——Chrome 重复 flag 后者胜，用户可覆写默认）。
    pub args: Vec<String>,
    /// 强制 port 通道（tungstenite WS）；非 unix 无 pipe 形态时自动生效。
    pub port_mode: bool,
    /// 并发 Chrome 实例上限（默认 1）。
    pub max_instances: usize,
}

impl Default for ChromeCfg {
    fn default() -> Self {
        Self {
            path: None,
            args: Vec::new(),
            port_mode: false,
            max_instances: 1,
        }
    }
}

impl ChromeCfg {
    /// 实际生效通道：显式 portMode 或非 unix（无 dup2 pipe 形态）。
    pub fn port_mode_effective(&self) -> bool {
        self.port_mode || !cfg!(unix)
    }
}

/// 系统候选查找：`CHROME_PATH` env → macOS /Applications/Google Chrome.app →
/// linux /usr/bin/{google-chrome,google-chrome-stable,chromium,chromium-browser} →
/// Windows %ProgramFiles% 家族。env 路径必须存在才算命中（脏值回落候选表）。
pub fn find_chrome() -> Option<String> {
    if let Ok(p) = std::env::var("CHROME_PATH")
        && !p.is_empty()
        && std::path::Path::new(&p).exists()
    {
        return Some(p);
    }
    chrome_candidates()
        .into_iter()
        .find(|c| std::path::Path::new(c).exists())
}

/// 候选表取口：测试覆写（「无 Chrome」确定性——平台表在装了 Chrome 的开发机上
/// 恒命中，env 清空不够）；生产路径恒走平台表。
#[cfg(test)]
static CANDIDATES_OVERRIDE: Mutex<Option<Vec<String>>> = Mutex::new(None);

/// 测试注入点：Some = 覆写平台候选表（cdp_tests 的 ENV_LOCK 守卫用例专用）。
#[cfg(test)]
pub(crate) fn candidates_override() -> &'static Mutex<Option<Vec<String>>> {
    &CANDIDATES_OVERRIDE
}

fn chrome_candidates() -> Vec<String> {
    #[cfg(test)]
    if let Some(v) = CANDIDATES_OVERRIDE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    {
        return v;
    }
    platform_candidates()
}

/// 平台候选表（CHROME_PATH 之后的固定顺序；按平台编译其一）。
#[allow(clippy::vec_init_then_push)]
fn platform_candidates() -> Vec<String> {
    #[cfg(target_os = "macos")]
    let candidates =
        vec!["/Applications/Google Chrome.app/Contents/MacOS/Google Chrome".to_string()];
    #[cfg(all(unix, not(target_os = "macos")))]
    let candidates: Vec<String> = [
        "/usr/bin/google-chrome",
        "/usr/bin/google-chrome-stable",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    #[cfg(windows)]
    let candidates: Vec<String> = ["ProgramFiles", "ProgramFiles(x86)", "LocalAppData"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .map(|base| format!("{base}\\Google\\Chrome\\Application\\chrome.exe"))
        .collect();
    candidates
}

// ===== 帧层（pipe：NUL 分隔 JSON；WS：每帧完整 JSON 归一化补 NUL）=====

/// 容量归还阈值：buf 已空且 capacity 超过此值 → 缩回 [`RECLAIM_TO`]。8MiB：
/// 常规 CDP 消息远小于此；256MiB PDF 级单消息解析完后 reader 缓冲不再数百 MiB
/// 常驻。仅在 buf **已空**时归还——半条残留时重置会丢数据。
const RECLAIM_THRESHOLD: usize = 8 * 1024 * 1024;
const RECLAIM_TO: usize = 64 * 1024;

/// 增量缓冲 + 完整性解析器：feed 任意分块，next_message 弹出完整消息。
pub(crate) struct FrameBuffer {
    buf: Vec<u8>,
    cap: usize,
    /// 已扫描确认无 NUL 的前缀长度（跨 next_message 调用保留——消除每次从 0
    /// 重扫的 O(n²)；消费消息随 drain 归零，feed 追加时保持不变）。
    scanned: usize,
}

impl FrameBuffer {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            buf: Vec::new(),
            cap,
            scanned: 0,
        }
    }

    pub(crate) fn feed(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    /// 内部 buf 当前容量（测试观测口：容量归还断言用；生产路径不读）。
    #[cfg(test)]
    pub(crate) fn buf_capacity(&self) -> usize {
        self.buf.capacity()
    }

    /// 弹出一条完整消息。`Ok(None)` = 需要更多字节；`Err` = 流损坏 / 在途超限
    /// （不可自愈，调用方应断开传输）。
    pub(crate) fn next_message(&mut self) -> Result<Option<Value>, String> {
        if self.buf.len() > self.cap {
            return Err(format!(
                "chrome: in-flight message exceeds {}MiB cap",
                self.cap >> 20
            ));
        }
        loop {
            let Some(pos) = self.buf[self.scanned..]
                .iter()
                .position(|&b| b == 0)
                .map(|p| p + self.scanned)
            else {
                self.scanned = self.buf.len();
                return Ok(None);
            };
            let seg = self.buf.drain(..=pos).collect::<Vec<u8>>();
            self.scanned = 0;
            // 容量归还：仅 buf 已空（半条残留时重置丢数据）且容量超阈值。
            if self.buf.is_empty() && self.buf.capacity() > RECLAIM_THRESHOLD {
                self.buf = Vec::with_capacity(RECLAIM_TO);
            }
            let seg = &seg[..seg.len() - 1];
            if seg.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            return serde_json::from_slice(seg)
                .map(Some)
                .map_err(|e| format!("chrome: corrupt pipe frame: {e}"));
        }
    }
}

// ===== pending 表（FfiGuard 取消语义）=====

/// 取消墓碑上限（blob FINISHED_TOMBSTONE_CAP 先例同形）：8B/条 × 1024 ≈ 8KiB 封顶；
/// 超限淘汰最早——id 单调不复用，淘汰后的迟到响应按未知 id 自然丢弃（无副作用）。
const CANCELLED_TOMBSTONE_CAP: usize = 1024;

pub(crate) struct PendingEntry {
    pub(crate) slot: Mutex<Option<Result<Value, ChromeError>>>,
}

/// 挂起 RPC 表：id → (owner 实例, 槽位)。resolve/take 三态与 work_pool WorkSlab 同形。
#[derive(Default)]
pub(crate) struct PendingSlab {
    entries: Mutex<HashMap<u64, (u64, Arc<PendingEntry>)>>,
    /// 取消墓碑 FIFO（[`CANCELLED_TOMBSTONE_CAP`] 封顶）：mark_cancel 即移除条目、
    /// id 入队——无应答的已取消 rpc 不再滞留到实例死亡；迟到响应查墓碑丢弃。
    tombstones: Mutex<VecDeque<u64>>,
}

impl PendingSlab {
    pub(crate) fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            tombstones: Mutex::new(VecDeque::new()),
        }
    }

    pub(crate) fn insert(&self, id: u64, owner: u64) -> Arc<PendingEntry> {
        let e = Arc::new(PendingEntry {
            slot: Mutex::new(None),
        });
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, (owner, e.clone()));
        e
    }

    /// pump 写结果。条目在 → 写槽位（take 消费时移除——resolve 不得移除，否则
    /// awaiter 轮询取空）；条目不在（已取消移除 / 未知 id）→ 查墓碑丢弃。
    pub(crate) fn resolve(&self, id: u64, result: Result<Value, ChromeError>) {
        let map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = map.get(&id) {
            *e.1.slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
            return;
        }
        drop(map);
        // 迟到响应：命中取消墓碑 = 显式丢弃（不复活槽位——id 单调不复用，复活
        // 无意义）；未命中（fire-and-forget 的 id=0 closeTarget 等）按未知 id 同样丢弃。
        let _tombstoned = self
            .tombstones
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&id);
    }

    /// awaiter 取结果（取走即移除）。**槽位未落值时条目留存**——否则首轮轮询即
    /// 消费掉条目，迟到的响应无处可写（真 Chrome 集成腿暴露的竞态）。
    pub(crate) fn take(&self, id: u64) -> Option<Result<Value, ChromeError>> {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let slot_ready = map
            .get(&id)
            .is_some_and(|(_, e)| e.slot.lock().unwrap_or_else(|e| e.into_inner()).is_some());
        if !slot_ready {
            return None;
        }
        map.remove(&id)
            .and_then(|(_, e)| e.slot.lock().unwrap_or_else(|e| e.into_inner()).take())
    }

    /// awaiter drop 标记取消：**即时移除条目**并把 id 记入墓碑 FIFO（v0.1.154 前
    /// 条目滞留到实例死亡/Die——无应答的超时 rpc 各占一条直至收场，长寿命进程
    /// 无界累积）。锁内原子：此后的迟到 resolve / resolve_instance 均不再见该条目。
    pub(crate) fn mark_cancel(&self, id: u64) {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if map.remove(&id).is_none() {
            return;
        }
        let mut t = self.tombstones.lock().unwrap_or_else(|e| e.into_inner());
        if t.len() >= CANCELLED_TOMBSTONE_CAP {
            t.pop_front();
        }
        t.push_back(id);
    }

    /// 单实例死亡：该实例全部 pending 落 `err`（其他实例不受牵连）。条目**保留
    /// 在表内**（awaiter 轮询 take 时取到 `err` 后自行移除）；已取消条目在
    /// mark_cancel 时即已移除，不经此路径。
    pub(crate) fn resolve_instance(&self, owner: u64, err: ChromeError) {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, (o, e)| {
            if *o != owner {
                return true;
            }
            let mut slot = e.slot.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_none() {
                *slot = Some(Err(err.clone()));
            }
            true
        });
    }

    /// 整表终局清场（pump Die）：drain 全表 + 墓碑。awaiter 已无可归（停机后
    /// 取值无意义），不写槽位。
    pub(crate) fn resolve_all(&self) {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.tombstones
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// 表内条目数（无泄漏断言用；生产路径不读）。
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// 取消墓碑 FIFO 快照（淘汰顺序断言用；生产路径不读）。
    #[cfg(test)]
    pub(crate) fn tombstones_snapshot(&self) -> Vec<u64> {
        self.tombstones
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .copied()
            .collect()
    }
}

/// JSON-RPC 分发：响应（带 id）→ 命中/未知 id 均进 resolve（未知 = no-op）；事件
/// （无 id）→ 忽略。返回是否按响应处理。
pub(crate) fn route_message(slab: &PendingSlab, msg: &Value) -> bool {
    let Some(id) = msg.get("id").and_then(Value::as_u64) else {
        return false;
    };
    if let Some(err) = msg.get("error") {
        let m = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("rpc error");
        slab.resolve(id, Err(ChromeError::Transport(format!("chrome: {m}"))));
    } else {
        slab.resolve(id, Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
    }
    true
}

/// FfiGuard：awaiter drop = mark_cancel（pending 取消语义的载体）。本任务同步 rpc
/// 经 mark_cancel 直达；T2 异步等待 future 将持本守卫（先例：work_pool PostTicket
/// future 的 Drop = mark_cancel）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct PendingGuard {
    slab: Arc<PendingSlab>,
    id: u64,
}

#[cfg_attr(not(test), allow(dead_code))]
impl PendingGuard {
    pub(crate) fn new(slab: &Arc<PendingSlab>, id: u64) -> Self {
        Self {
            slab: slab.clone(),
            id,
        }
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.slab.mark_cancel(self.id);
    }
}

// ===== 泵与实例状态 =====

/// WS 通道流（已握手）。读写两半经 `split` 分属 reader task 与泵循环。
type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// 待注册的传输（宿主侧 spawn/解析已完成；WS 只带 url，握手在泵 runtime 内做——
/// tokio net 依赖 runtime 上下文）。
enum TransportEnds {
    #[cfg(unix)]
    Pipe {
        read: std::fs::File,
        write: std::fs::File,
    },
    Port(String),
}

enum ReadHalf {
    #[cfg(unix)]
    Pipe(tokio::io::unix::AsyncFd<std::fs::File>),
    Port(futures::stream::SplitStream<WsStream>),
}

enum WriteHalf {
    #[cfg(unix)]
    Pipe(tokio::io::unix::AsyncFd<std::fs::File>),
    Port(futures::stream::SplitSink<WsStream, tokio_tungstenite::tungstenite::Message>),
}

/// Chrome 实例元数据（跨线程共享；session/target 全部经 instances Mutex 读写）。
struct Instance {
    pid: u32,
    dead: Arc<AtomicBool>,
    session: Option<String>,
    target: Option<String>,
    /// 非 unix（port 通道）：Child 留在实例上供 kill（unix 走 pgid 组杀 + reap 线程）。
    #[cfg(not(unix))]
    child: Option<std::process::Child>,
}

struct Core {
    cfg: ChromeCfg,
    /// serve 生命周期目录下的 Chrome profile 根（per-instance 子目录见 `profile_for`）。
    profile: PathBuf,
    slab: PendingSlab,
    next_msg_id: AtomicU64,
    next_inst_id: AtomicU64,
    instances: Mutex<HashMap<u64, Instance>>,
    /// 在途 spawn 占位（max_instances TOCTOU 补丁）：spawn+握手是秒级窗口，仅查
    /// instances 会让并发双请求同读 live=0 双 spawn——「live 计数 + 占位判定 +
    /// 占位自增」在 instances 锁内作一个原子单元（本字段全部读写也都在该锁内）；
    /// 占位随 spawn_and_start 返回释放（成功=实例已注册顶上 live，失败=无残留）。
    /// 占位期间实例尚无 map 条目，不经 kill/rpc 路径。
    in_flight: Mutex<usize>,
    writers: Mutex<HashMap<u64, WriteHalf>>,
    /// 泵命令通道（ensure_pump 后置位；manager rpc 的发送口）。
    cmd_tx: OnceLock<tokio::sync::mpsc::UnboundedSender<Cmd>>,
}

impl Core {
    fn profile_for(&self, inst: u64) -> PathBuf {
        self.profile.join(format!("inst-{inst}"))
    }

    fn live_instances(&self) -> usize {
        self.instances
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|i| !i.dead.load(Ordering::SeqCst))
            .count()
    }

    /// 占位判定（TOCTOU 原子单元）：非 dead 实例数 + 在途占位 ≥ max → Err 冻结文案；
    /// 否则占位自增放行。调用方 spawn 结束（无论成败）必须 [`Core::release_slot`]。
    fn reserve_slot(&self) -> Result<(), ChromeError> {
        let map = self.instances.lock().unwrap_or_else(|e| e.into_inner());
        let mut flight = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        let live = map
            .values()
            .filter(|i| !i.dead.load(Ordering::SeqCst))
            .count();
        if live + *flight >= self.cfg.max_instances {
            return Err(ChromeError::Launch(format!(
                "chrome: instance limit reached (live={live}, max={})",
                self.cfg.max_instances
            )));
        }
        *flight += 1;
        Ok(())
    }

    /// 占位释放（spawn_and_start 返回即调；与 reserve 同持 instances 锁——
    /// 释放在锁外落会被并发 reserve 的「读 map 早、读 flight 晚」插队漏计）。
    fn release_slot(&self) {
        let _map = self.instances.lock().unwrap_or_else(|e| e.into_inner());
        let mut flight = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        *flight = flight.saturating_sub(1);
    }

    /// 死亡 funnel（一次性翻转）：杀进程 + 断写半 + 该实例 pending 全落 `err` +
    /// profile 子目录清理。
    fn fail_instance(&self, inst: u64, err: ChromeError) {
        let profile = {
            let mut map = self.instances.lock().unwrap_or_else(|e| e.into_inner());
            let Some(i) = map.get_mut(&inst) else {
                return;
            };
            if i.dead.swap(true, Ordering::SeqCst) {
                return;
            }
            kill_group(i.pid);
            #[cfg(not(unix))]
            if let Some(c) = i.child.as_mut() {
                let _ = c.kill();
            }
            i.session = None;
            i.target = None;
            self.profile_for(inst)
        };
        self.writers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&inst);
        self.slab.resolve_instance(inst, err);
        let _ = std::fs::remove_dir_all(profile);
    }
}

/// 组杀：unix `kill(-pgid, SIGKILL)`（spawn 时 process_group(0)，pgid = pid；exec.rs
/// kill_tree 同款）；非 unix 无进程组原语，child kill 由调用方处理。
#[cfg(unix)]
fn kill_group(pid: u32) {
    // SAFETY: kill(2) 仅向目标进程组发送信号，无内存语义。
    unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
}

#[cfg(not(unix))]
fn kill_group(pid: u32) {
    let _ = pid;
}

// ===== profile 根跨进程清扫（终审补丁：`.oj-chrome/p<pid>` 无 sweep 则每次重启净增一个完整 profile 目录）=====

/// 进程存在性探测（kill 信号 0）。EPERM = 存在但无权发信号——保守按存活
/// （同 config_dir 多进程部署防误删他用户进程的活 profile）。
#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    // SAFETY: kill(2) 信号 0 仅做存在性/权限探测，无信号语义。
    if unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() != Some(libc::EPERM)
}

/// 扫 `<chrome_dir>/p<pid>` 兄弟目录，清无主者（重启换 pid 后旧进程的整棵 profile
/// 根不再被引用）。单例创建处调用一次；best-effort——IO 失败静默，下次启动再试。
/// 存活判定：unix `kill(pid, 0)` 探活（存活/EPERM → 保留）；非 unix 无探活原语，
/// 保守跳过跨 pid 清扫（防同 config_dir 第二进程误删首进程活 profile）；非 `p<数字>`
/// 名与自身 pid 跳过。
pub fn sweep_stale_profile_roots(chrome_dir: &std::path::Path, own_pid: u32) {
    let Ok(entries) = std::fs::read_dir(chrome_dir) else {
        return;
    };
    for e in entries.flatten() {
        let Some(pid) = e
            .file_name()
            .to_str()
            .and_then(|n| n.strip_prefix('p'))
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == own_pid || !can_sweep_pid(pid) {
            continue;
        }
        let _ = std::fs::remove_dir_all(e.path());
    }
}

#[cfg(unix)]
fn can_sweep_pid(pid: u32) -> bool {
    !process_alive(pid)
}

// shortcut: Windows 无进程探活原语，跳过跨 pid 清扫；接入 windows-sys OpenProcess 探活后恢复。
#[cfg(not(unix))]
fn can_sweep_pid(pid: u32) -> bool {
    let _ = pid;
    false
}

/// 泵命令。
enum Cmd {
    /// 注册传输（AsyncFd 包装 / WS 握手 + split），启动 reader task；结果经 sync 通道
    /// 回执（launch 的同步调用线程等待）。
    Start {
        inst: u64,
        t: TransportEnds,
        reply: std::sync::mpsc::SyncSender<Result<(), String>>,
    },
    /// 发送一条原始 JSON 文本（pipe 侧由泵补 NUL 终止）。
    Send { inst: u64, msg: String },
    /// 取消三路 closeTarget 之一：job 取消/失败收尾（fire-and-forget）。
    CloseTarget { inst: u64 },
    /// 停机：kill 全部实例 + 清表 + 清 slab。
    Die,
}

// ===== ChromeManager（进程级单例泵的宿主；T2 依赖签名冻结）=====

pub struct ChromeManager {
    core: Arc<Core>,
    pump: Mutex<Option<PumpHandle>>,
}

struct PumpHandle {
    cmd_tx: tokio::sync::mpsc::UnboundedSender<Cmd>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl ChromeManager {
    /// 构造（无副作用：不拉线程、不 sweep；首启懒拉泵 + spawn 前 sweep）。
    /// `root` = serve 生命周期目录；profile = `<root>/chrome-profile/inst-<id>`。
    pub fn new(cfg: ChromeCfg, root: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            core: Arc::new(Core {
                profile: root.join("chrome-profile"),
                cfg,
                slab: PendingSlab::new(),
                next_msg_id: AtomicU64::new(1),
                next_inst_id: AtomicU64::new(1),
                instances: Mutex::new(HashMap::new()),
                in_flight: Mutex::new(0),
                writers: Mutex::new(HashMap::new()),
                cmd_tx: OnceLock::new(),
            }),
            pump: Mutex::new(None),
        })
    }

    /// 存活实例数（shutdown 后归零；测试观测口）。
    pub fn live_instances(&self) -> usize {
        self.core.live_instances()
    }

    /// 单实例语义（JS 面 `chrome.*` 承诺面，T2）：取当前活跃实例 id；无则懒启动。
    /// maxInstances>1 的多实例分派只在 Rust API 面（launch 显式拿 id），JS 面不做。
    pub fn ensure_active(&self) -> Result<u64, ChromeError> {
        let map = self
            .core
            .instances
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((&id, _)) = map.iter().find(|(_, i)| !i.dead.load(Ordering::SeqCst)) {
            return Ok(id);
        }
        drop(map);
        self.launch()
    }

    /// 拉起一个 Chrome 实例，返回实例 id。max_instances 满 → Launch（占位判定在
    /// instances 锁内——spawn 秒级窗口内并发的第二个请求不再读出 live=0 双 spawn）。
    pub fn launch(&self) -> Result<u64, ChromeError> {
        let path = self.resolve_path()?;
        self.ensure_pump()?;
        self.core.reserve_slot()?;
        let inst = self.core.next_inst_id.fetch_add(1, Ordering::SeqCst);
        let r = self.spawn_and_start(inst, &path);
        self.core.release_slot();
        r.map(|_| inst)
    }

    fn resolve_path(&self) -> Result<String, ChromeError> {
        self.core
            .cfg
            .path
            .clone()
            .or_else(find_chrome)
            .ok_or(ChromeError::NoChrome)
    }

    /// 泵线程懒拉（进程级单例：一个 manager 一条泵线程，own current_thread runtime）。
    fn ensure_pump(&self) -> Result<(), ChromeError> {
        let mut pump = self.pump.lock().unwrap_or_else(|e| e.into_inner());
        if pump.is_some() {
            return Ok(());
        }
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Cmd>();
        let core = self.core.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        let thread = std::thread::Builder::new()
            .name("oj-chrome-pump".into())
            .spawn(move || pump_main(core, rx, ready_tx))
            .map_err(|e| ChromeError::Launch(format!("chrome: pump thread spawn: {e}")))?;
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {
                let _ = self.core.cmd_tx.set(tx.clone());
                *pump = Some(PumpHandle {
                    cmd_tx: tx,
                    thread: Mutex::new(Some(thread)),
                });
                Ok(())
            }
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(ChromeError::Transport(e))
            }
            Err(_) => Err(ChromeError::Launch("chrome: pump startup timed out".into())),
        }
    }

    /// spawn + 传输连接 + reader 上泵；断线/崩溃退避重拉（500ms 起 ×2，最多 3 次）。
    fn spawn_and_start(&self, inst: u64, path: &str) -> Result<(), ChromeError> {
        let mut last = String::new();
        for attempt in 0..RELAUNCH_MAX_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(RELAUNCH_BACKOFF * (1u32 << (attempt - 1)));
            }
            self.sweep_profile(inst);
            match self.try_spawn_once(inst, path) {
                Ok(()) => return Ok(()),
                Err(e) => last = e.to_string(),
            }
        }
        Err(ChromeError::Launch(format!(
            "chrome: launch failed after {RELAUNCH_MAX_ATTEMPTS} attempts: {last}"
        )))
    }

    /// spawn 前 sweep 上次残留（SingletonLock/缓存）：该实例 profile 子目录整删重建
    /// （仅本实例子目录——并发实例各自独立 user-data-dir，不互踩）。
    fn sweep_profile(&self, inst: u64) {
        let dir = self.core.profile_for(inst);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
    }

    fn default_args(&self, inst: u64) -> Vec<String> {
        let mut v = vec![
            "--headless=new".to_string(),
            "--disable-dev-shm-usage".to_string(),
            "--force-device-scale-factor=2".to_string(),
            format!("--user-data-dir={}", self.core.profile_for(inst).display()),
            "--no-first-run".to_string(),
            "about:blank".to_string(),
        ];
        // sandbox 默认保留（spec 冻结）：默认参数不含 --no-sandbox；容器场景经 cfg.args
        // 显式声明。用户参数在后（Chrome 重复 flag 后者胜，可覆写默认）。
        v.extend(self.core.cfg.args.iter().cloned());
        v
    }

    fn try_spawn_once(&self, inst: u64, path: &str) -> Result<(), ChromeError> {
        if self.core.cfg.port_mode_effective() {
            self.try_spawn_once_port(inst, path)
        } else {
            #[cfg(unix)]
            {
                self.try_spawn_once_pipe(inst, path)
            }
            #[cfg(not(unix))]
            {
                Err(ChromeError::Launch(
                    "chrome: pipe transport unavailable on this platform".into(),
                ))
            }
        }
    }

    /// pipe 通道：std Command + pre_exec dup2（unsafe 集中 [`unix_pipe`]）。
    #[cfg(unix)]
    fn try_spawn_once_pipe(&self, inst: u64, path: &str) -> Result<(), ChromeError> {
        use std::os::unix::io::{FromRawFd, IntoRawFd};
        use std::os::unix::process::CommandExt as _;

        let (child_read_src, host_write) =
            unix_pipe::pipe_pair().map_err(|e| ChromeError::Launch(format!("pipe: {e}")))?;
        let (host_read, child_write_src) =
            unix_pipe::pipe_pair().map_err(|e| ChromeError::Launch(format!("pipe: {e}")))?;
        // 子进程侧：fd3 ← pipe1 读端（宿主命令）、fd4 ← pipe2 写端（协议消息）。
        let fd3_src = child_read_src.into_raw_fd();
        let fd4_src = child_write_src.into_raw_fd();
        let parent_ends = [fd3_src, fd4_src];

        let mut cmd = std::process::Command::new(path);
        cmd.args(self.default_args(inst))
            .arg("--remote-debugging-pipe")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .process_group(0);
        let tail = Arc::new(Mutex::new(String::new()));
        let tail2 = tail.clone();
        // SAFETY: pre_exec 在 fork 后 exec 前的单线程窗口执行，函数体仅含
        // async-signal-safe 原语（fcntl/dup2/close，见 unix_pipe::child_dup2 注释）。
        unsafe {
            cmd.pre_exec(move || unix_pipe::child_dup2(fd3_src, fd4_src, &parent_ends));
        }
        let mut child = cmd.spawn().map_err(|e| {
            // spawn 失败：原始 fd 不再由 File 持有（into_raw_fd 已消耗），手动回收。
            // SAFETY: close(2) 释放两个 pipe 端；此处无并发所有权。
            for fd in parent_ends {
                unsafe { libc::close(fd) };
            }
            ChromeError::Launch(format!("spawn '{path}': {e}"))
        })?;
        let pid = child.id();
        // 父进程侧收回子进程两端并 drop（= close），杜绝泄漏副本。
        drop(unsafe { std::fs::File::from_raw_fd(fd3_src) });
        drop(unsafe { std::fs::File::from_raw_fd(fd4_src) });
        let nonblock = unix_pipe::set_nonblocking(&host_write)
            .and_then(|()| unix_pipe::set_nonblocking(&host_read));
        if let Err(e) = nonblock {
            // 同形孤儿击杀（评审 R1）：早退前不留常驻 Chrome。
            kill_group(pid);
            let _ = child.wait();
            return Err(ChromeError::Launch(format!("nonblock: {e}")));
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_stderr_tail(stderr, tail2);
        }
        // 失败路径 reap：waitpid 收尸防僵尸（exec.rs reap 纪律）。
        let _ = std::thread::Builder::new()
            .name(format!("oj-chrome-reap-{pid}"))
            .spawn(move || {
                let _ = child.wait();
            });
        self.register_instance(inst, pid);
        if let Err(e) = self.start_on_pump(
            inst,
            TransportEnds::Pipe {
                read: host_read,
                write: host_write,
            },
        ) {
            // 传输注册失败：杀进程组 + 清 pending（不留无 reader 的僵尸实例）。
            self.core
                .fail_instance(inst, ChromeError::Transport(e.to_string()));
            return Err(e);
        }
        Ok(())
    }

    /// port 通道：`--remote-debugging-port=0` → stderr 解析 `DevTools listening on
    /// ws://127.0.0.1:PORT/devtools/browser/<uuid>` → tungstenite（泵 runtime 内握手）。
    fn try_spawn_once_port(&self, inst: u64, path: &str) -> Result<(), ChromeError> {
        let mut cmd = std::process::Command::new(path);
        cmd.args(self.default_args(inst))
            .arg("--remote-debugging-port=0")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        // cfg!() 只求值不摘除代码体，Windows 上 CommandExt 不存在——必须属性门。
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| ChromeError::Launch(format!("spawn '{path}': {e}")))?;
        let pid = child.id();
        let Some(stderr) = child.stderr.take() else {
            return Err(ChromeError::Launch("chrome: stderr not piped".into()));
        };
        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<String, String>>(1);
        std::thread::Builder::new()
            .name("oj-chrome-stderr".into())
            .spawn(move || {
                use std::io::BufRead;
                let reader = std::io::BufReader::new(stderr);
                let mut last = String::new();
                let mut found = false;
                for line in reader.lines() {
                    match line {
                        Ok(l) => {
                            if found {
                                continue; // URL 已回执：只续排空（评审 R1——stderr 64KiB
                                // 内核缓冲无人读会反向阻塞 Chrome 冻结全部 rpc）
                            }
                            if let Some(url) = l.trim().strip_prefix("DevTools listening on ") {
                                let _ = tx.send(Ok(url.trim().to_string()));
                                found = true;
                                continue;
                            }
                            last = l;
                        }
                        Err(e) => {
                            if !found {
                                let _ = tx.send(Err(format!("stderr read: {e}")));
                            }
                            return;
                        }
                    }
                }
                if !found {
                    let _ = tx.send(Err(format!(
                        "chrome exited before DevTools listening (last stderr: {last})"
                    )));
                }
            })
            .map_err(|e| ChromeError::Launch(format!("stderr thread: {e}")))?;
        let url = match rx.recv_timeout(Duration::from_secs(15)) {
            Ok(r) => r.map_err(ChromeError::Launch)?,
            // 启动超时孤儿击杀（评审 R1）：child 尚未移交，先杀组再收尸——不留常驻 Chrome。
            Err(_) => {
                kill_group(pid);
                let _ = child.kill();
                let _ = child.wait();
                return Err(ChromeError::Launch(
                    "chrome: DevTools listening not seen in 15s".into(),
                ));
            }
        };
        self.register_instance(inst, pid);
        #[cfg(not(unix))]
        {
            if let Some(i) = self
                .core
                .instances
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(&inst)
            {
                i.child = Some(child);
            }
        }
        #[cfg(unix)]
        {
            // 失败路径 reap：waitpid 收尸防僵尸。
            let _ = std::thread::Builder::new()
                .name(format!("oj-chrome-reap-{pid}"))
                .spawn(move || {
                    let _ = child.wait();
                });
        }
        if let Err(e) = self.start_on_pump(inst, TransportEnds::Port(url)) {
            self.core
                .fail_instance(inst, ChromeError::Transport(e.to_string()));
            return Err(e);
        }
        Ok(())
    }

    fn register_instance(&self, inst: u64, pid: u32) {
        self.core
            .instances
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                inst,
                Instance {
                    pid,
                    dead: Arc::new(AtomicBool::new(false)),
                    session: None,
                    target: None,
                    #[cfg(not(unix))]
                    child: None,
                },
            );
    }

    /// 把传输交给泵 runtime 注册（AsyncFd/WS 握手/split 必须在 runtime 内）。
    fn start_on_pump(&self, inst: u64, t: TransportEnds) -> Result<(), ChromeError> {
        let tx = self
            .core
            .cmd_tx
            .get()
            .ok_or_else(|| ChromeError::Transport("chrome: pump not started".into()))?;
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        tx.send(Cmd::Start {
            inst,
            t,
            reply: reply_tx,
        })
        .map_err(|_| ChromeError::Transport("chrome: pump shut down".into()))?;
        reply_rx
            .recv_timeout(Duration::from_secs(15))
            .map_err(|_| ChromeError::Transport("chrome: pump did not ack transport".into()))?
            .map_err(ChromeError::Transport)
    }

    /// 实例存活（dead → 退避重拉同 id；未知 → TargetClosed）。
    fn ensure_alive(&self, inst: u64) -> Result<(), ChromeError> {
        let dead = self
            .core
            .instances
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&inst)
            .map(|i| i.dead.load(Ordering::SeqCst));
        match dead {
            None => Err(ChromeError::TargetClosed),
            Some(false) => Ok(()),
            Some(true) => {
                let path = self.resolve_path()?;
                // respawn 同占位（同 max 判定）：respawn 秒级窗口内并发 launch 不再
                // 另开新实例破 max_instances（此窗内本实例 dead 不计 live，靠占位挡）。
                self.core.reserve_slot()?;
                let r = self.spawn_and_start(inst, &path);
                self.core.release_slot();
                r
            }
        }
    }

    /// 同步 RPC：pending 入账 → 泵发送 → 阻塞轮询取结果（无 waker 轮询退避，
    /// await_ffi 同款）。超时 = mark_cancel + 三路 closeTarget（best-effort）。
    fn rpc(
        &self,
        inst: u64,
        method: &str,
        params: Value,
        session: Option<&str>,
        deadline: Duration,
    ) -> Result<Value, ChromeError> {
        let tx = self
            .core
            .cmd_tx
            .get()
            .ok_or_else(|| ChromeError::Transport("chrome: pump not started".into()))?;
        let id = self.core.next_msg_id.fetch_add(1, Ordering::SeqCst);
        self.core.slab.insert(id, inst);
        let mut msg = json!({ "id": id, "method": method });
        if let Some(s) = session {
            msg["sessionId"] = Value::String(s.to_string());
        }
        if !params.is_null() {
            msg["params"] = params;
        }
        if tx
            .send(Cmd::Send {
                inst,
                msg: msg.to_string(),
            })
            .is_err()
        {
            self.core.slab.take(id);
            return Err(ChromeError::Transport("chrome: pump shut down".into()));
        }
        let t0 = Instant::now();
        loop {
            if let Some(r) = self.core.slab.take(id) {
                return match r {
                    Ok(v) => Ok(v),
                    // pump 写失败 funnel 已映射 TargetClosed / Transport。
                    Err(e) => Err(e),
                };
            }
            if t0.elapsed() >= deadline {
                self.core.slab.mark_cancel(id);
                let _ = tx.send(Cmd::CloseTarget { inst });
                return Err(ChromeError::Timeout);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// 取实例当前 session（无则建：about:blank tab + attach + Page.enable）。
    fn ensure_session(&self, inst: u64) -> Result<String, ChromeError> {
        {
            let map = self
                .core
                .instances
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(i) = map.get(&inst)
                && let Some(s) = &i.session
            {
                return Ok(s.clone());
            }
        }
        let r = self.rpc(
            inst,
            "Target.createTarget",
            json!({ "url": "about:blank" }),
            None,
            RPC_DEADLINE,
        )?;
        let target = r
            .get("targetId")
            .and_then(Value::as_str)
            .ok_or_else(|| ChromeError::Transport("chrome: createTarget missing targetId".into()))?
            .to_string();
        let session = match self.attach(inst, &target) {
            Ok(s) => s,
            Err(e) => {
                // attach 失败的 tab 兜底关闭（泄漏防护）。
                let _ = self.rpc(
                    inst,
                    "Target.closeTarget",
                    json!({ "targetId": target }),
                    None,
                    RPC_DEADLINE,
                );
                return Err(e);
            }
        };
        // Page.enable 尽力而为（个别版本 pipe 通道可能缺席个别域；不阻塞业务原语）。
        let _ = self.rpc(inst, "Page.enable", json!({}), Some(&session), RPC_DEADLINE);
        if let Some(i) = self
            .core
            .instances
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&inst)
        {
            i.session = Some(session.clone());
            i.target = Some(target);
        }
        Ok(session)
    }

    fn attach(&self, inst: u64, target: &str) -> Result<String, ChromeError> {
        let r = self.rpc(
            inst,
            "Target.attachToTarget",
            json!({ "targetId": target, "flatten": true }),
            None,
            RPC_DEADLINE,
        )?;
        r.get("sessionId")
            .and_then(Value::as_str)
            .map(String::from)
            .ok_or_else(|| {
                ChromeError::Transport("chrome: attachToTarget missing sessionId".into())
            })
    }

    /// 新 tab（job 锚点）：createTarget(url) → attach(flatten) → Page.enable（尽力），
    /// 槽位先记（轮询期取消也能 closeTarget 兜底）。attach 失败的 tab 兜底关闭。
    fn create_tab(&self, inst: u64, url: &str) -> Result<(String, Option<String>), ChromeError> {
        let r = self.rpc(
            inst,
            "Target.createTarget",
            json!({ "url": url }),
            None,
            NAV_DEADLINE,
        )?;
        let target = r
            .get("targetId")
            .and_then(Value::as_str)
            .ok_or_else(|| ChromeError::Transport("chrome: createTarget missing targetId".into()))?
            .to_string();
        let session = match self.attach(inst, &target) {
            Ok(s) => s,
            Err(e) => {
                let _ = self.rpc(
                    inst,
                    "Target.closeTarget",
                    json!({ "targetId": target }),
                    None,
                    RPC_DEADLINE,
                );
                return Err(e);
            }
        };
        let _ = self.rpc(inst, "Page.enable", json!({}), Some(&session), RPC_DEADLINE);
        if let Some(i) = self
            .core
            .instances
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&inst)
        {
            i.session = Some(session.clone());
            i.target = Some(target.clone());
        }
        Ok((session, Some(target)))
    }

    /// 导航：实例已有 session 则复用当前 tab（脚本开关等会话态跨导航保持——
    /// Emulation 域是 per-session 的，每次换 tab 会静默复位；tab 被外部关闭时
    /// 清槽回落新 tab）；无 session 则新 tab（job 锚点，防实例间互踩）。就绪等待
    /// 用 document.readyState 轮询（真 Chrome 冒烟核实：pipe 通道比事件更稳，
    /// 不受 Page.enable 域缺席影响）。
    pub fn navigate(&self, inst: u64, url: &str) -> Result<(), ChromeError> {
        self.ensure_alive(inst)?;
        let existing = {
            let map = self
                .core
                .instances
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.get(&inst)
                .map(|i| (i.session.clone(), i.target.clone()))
        };
        let reused_stale;
        let (session, new_target) = if let Some((Some(s), old_target)) = existing {
            match self.rpc(
                inst,
                "Page.navigate",
                json!({ "url": url }),
                Some(&s),
                NAV_DEADLINE,
            ) {
                Ok(_) => {
                    reused_stale = false;
                    (s, None)
                }
                // 会话可能已失效（tab 被外部关闭）：尽力关掉旧 tab 后回落新 tab。
                // 旧 tab 真没了 closeTarget 自然失败（no-op）；rpc 是瞬时误报时
                // 旧 tab 还活着，不关掉就是死标签页累积（v0.1.154 审查）。
                Err(_) => {
                    if let Some(t) = old_target {
                        let _ = self.rpc(
                            inst,
                            "Target.closeTarget",
                            json!({ "targetId": t }),
                            None,
                            RPC_DEADLINE,
                        );
                    }
                    if let Some(i) = self
                        .core
                        .instances
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get_mut(&inst)
                    {
                        i.session = None;
                        i.target = None;
                    }
                    reused_stale = true;
                    self.create_tab(inst, url)?
                }
            }
        } else {
            // 无 session：槽里若残留旧 target（此前 rpc 失败未清槽的不一致态），
            // 同样尽力关掉再开新 tab。
            reused_stale = false;
            if let Some((_, Some(t))) = &existing {
                let _ = self.rpc(
                    inst,
                    "Target.closeTarget",
                    json!({ "targetId": t }),
                    None,
                    RPC_DEADLINE,
                );
            }
            self.create_tab(inst, url)?
        };
        // 记槽（复用成功路径槽位已是现值；新 tab / 复用失效路径在此写）。
        let dirty = reused_stale || new_target.is_some();
        if dirty
            && let Some(i) = self
                .core
                .instances
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(&inst)
        {
            i.session = Some(session.clone());
            if let Some(t) = &new_target {
                i.target = Some(t.clone());
            }
        }
        let t0 = Instant::now();
        loop {
            let v = self.rpc(
                inst,
                "Runtime.evaluate",
                json!({ "expression": "document.readyState", "returnByValue": true }),
                Some(&session),
                Duration::from_secs(2),
            );
            if let Ok(v) = v
                && v.pointer("/result/value") == Some(&json!("complete"))
            {
                break;
            }
            if t0.elapsed() >= NAV_DEADLINE {
                // 导航超时的 tab 兜底关闭（三路 closeTarget 之失败路；仅新 tab）。
                if let Some(target) = new_target {
                    let _ = self.rpc(
                        inst,
                        "Target.closeTarget",
                        json!({ "targetId": target }),
                        None,
                        RPC_DEADLINE,
                    );
                }
                return Err(ChromeError::Timeout);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    /// 在当前 tab 上求值（returnByValue + awaitPromise）。
    pub fn evaluate(
        &self,
        inst: u64,
        expr: &str,
        timeout: Duration,
    ) -> Result<EvalOutcome, ChromeError> {
        self.ensure_alive(inst)?;
        let session = self.ensure_session(inst)?;
        let v = self.rpc(
            inst,
            "Runtime.evaluate",
            json!({ "expression": expr, "returnByValue": true, "awaitPromise": true }),
            Some(&session),
            timeout,
        )?;
        // rpc 已解到 msg["result"]（evaluate 的返回体）：exceptionDetails 在顶层，
        // RemoteObject 在 result.result。
        if let Some(details) = v.get("exceptionDetails") {
            let exc = details
                .pointer("/exception/description")
                .and_then(Value::as_str)
                .or_else(|| details.get("text").and_then(Value::as_str))
                .unwrap_or("unknown exception")
                .to_string();
            return Ok(EvalOutcome {
                value: Value::Null,
                exception: Some(exc),
            });
        }
        let value = v.pointer("/result/value").cloned().unwrap_or(Value::Null);
        let got = serde_json::to_vec(&value)
            .map_err(|e| ChromeError::Transport(format!("chrome: eval encode: {e}")))?
            .len() as u64;
        if got > MAX_EVAL_BYTES {
            return Err(ChromeError::PayloadOverLimit {
                got,
                limit: MAX_EVAL_BYTES,
            });
        }
        Ok(EvalOutcome {
            value,
            exception: None,
        })
    }

    /// 当前 tab 打印 PDF（opts 原样透传 Page.printToPDF params）。
    pub fn print_to_pdf(&self, inst: u64, opts: Value) -> Result<Vec<u8>, ChromeError> {
        self.ensure_alive(inst)?;
        let session = self.ensure_session(inst)?;
        let params = if opts.is_null() { json!({}) } else { opts };
        let v = self.rpc(
            inst,
            "Page.printToPDF",
            params,
            Some(&session),
            PDF_DEADLINE,
        )?;
        // rpc 已解到 msg["result"]（printToPDF 的返回体）：data 在顶层。
        let data = v
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| ChromeError::Transport("chrome: printToPDF missing data".into()))?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|e| ChromeError::Transport(format!("chrome: pdf base64: {e}")))?;
        if bytes.len() as u64 > MAX_PDF_BYTES {
            return Err(ChromeError::PayloadOverLimit {
                got: bytes.len() as u64,
                limit: MAX_PDF_BYTES,
            });
        }
        Ok(bytes)
    }

    /// 当前 tab 截图（opts 原样透传 Page.captureScreenshot params；captureBeyondViewport
    /// 由调用方显式给出，支持文档坐标 clip 截取视口外元素）。
    pub fn capture_screenshot(&self, inst: u64, opts: Value) -> Result<Vec<u8>, ChromeError> {
        self.ensure_alive(inst)?;
        let session = self.ensure_session(inst)?;
        let params = if opts.is_null() { json!({}) } else { opts };
        let v = self.rpc(
            inst,
            "Page.captureScreenshot",
            params,
            Some(&session),
            PDF_DEADLINE,
        )?;
        let data = v
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| ChromeError::Transport("chrome: screenshot missing data".into()))?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|e| ChromeError::Transport(format!("chrome: screenshot base64: {e}")))?;
        if bytes.len() as u64 > MAX_PDF_BYTES {
            return Err(ChromeError::PayloadOverLimit {
                got: bytes.len() as u64,
                limit: MAX_PDF_BYTES,
            });
        }
        Ok(bytes)
    }

    /// 当前 tab 视口覆盖（opts 原样透传 Emulation.setDeviceMetricsOverride params：
    /// width/height/deviceScaleFactor/mobile）。
    pub fn set_device_metrics(&self, inst: u64, opts: Value) -> Result<(), ChromeError> {
        self.ensure_alive(inst)?;
        let session = self.ensure_session(inst)?;
        let params = if opts.is_null() { json!({}) } else { opts };
        self.rpc(
            inst,
            "Emulation.setDeviceMetricsOverride",
            params,
            Some(&session),
            RPC_DEADLINE,
        )?;
        Ok(())
    }
    /// 真 Chrome 冒烟核实：disable 后 Runtime.evaluate 仍可用，页面脚本不执行。
    pub fn set_script_execution_disabled(
        &self,
        inst: u64,
        disabled: bool,
    ) -> Result<(), ChromeError> {
        self.ensure_alive(inst)?;
        let session = self.ensure_session(inst)?;
        self.rpc(
            inst,
            "Emulation.setScriptExecutionDisabled",
            json!({ "value": disabled }),
            Some(&session),
            RPC_DEADLINE,
        )?;
        Ok(())
    }

    /// 关闭当前 tab 并清槽（三路 closeTarget 之显式完成路）。
    pub fn close_target(&self, inst: u64) -> Result<(), ChromeError> {
        self.ensure_alive(inst)?;
        let target = {
            let map = self
                .core
                .instances
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let Some(i) = map.get(&inst) else {
                return Err(ChromeError::TargetClosed);
            };
            i.target.clone()
        };
        let Some(target) = target else {
            return Ok(());
        };
        let r = self.rpc(
            inst,
            "Target.closeTarget",
            json!({ "targetId": target }),
            None,
            RPC_DEADLINE,
        );
        // 只在 rpc 成功时清槽：rpc 失败（Timeout/瞬断）时 tab 多半还活着，清槽会让
        // 后续 ensure_session 再开一个——旧 tab 泄漏到实例死亡（v0.1.154 审查）。
        // 残留槽位的收敛由 navigate 的 stale-session 回退兜住。
        if r.is_ok()
            && let Some(i) = self
                .core
                .instances
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(&inst)
        {
            i.session = None;
            i.target = None;
        }
        r.map(|_| ())
    }

    /// 停机：kill 全部实例进程组 + join 泵线程（阻塞；测试/卸载收场防泄漏）。
    pub fn shutdown_join(&self) {
        let handle = {
            let mut pump = self.pump.lock().unwrap_or_else(|e| e.into_inner());
            pump.as_mut().map(|h| {
                let _ = h.cmd_tx.send(Cmd::Die);
                h.thread.lock().unwrap_or_else(|e| e.into_inner()).take()
            })
        };
        if let Some(Some(t)) = handle {
            let _ = t.join();
        }
    }
}

impl Drop for ChromeManager {
    fn drop(&mut self) {
        // 尽力通知停机（不 join：Drop 不阻塞；pipe 模式进程随父死，port 模式由 Die 杀）。
        if let Some(h) = self.pump.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            let _ = h.cmd_tx.send(Cmd::Die);
        }
    }
}

// ===== JS 面异步 op（T2 v0.1.153 P4）：manager 调用是同步阻塞（轮询退避），
// spawn_blocking 包裹（主 isolate event loop 在 tokio 上下文，handle 可达——
// chrome_global_evaluate_roundtrip 真腿在 current_thread runtime 实测）；
// 错误上抛 = ChromeError Display（bootstrap 胶水转 kind:"chrome" 信封 reject）=====

/// StableState.chrome 取口：未注入（裸嵌入式零接线）= 冻结 NoChrome 文案 fail-closed。
fn chrome_mgr(state: &OpState) -> Result<Arc<ChromeManager>, JsErrorBox> {
    state
        .borrow::<Arc<StableState>>()
        .chrome
        .clone()
        .ok_or_else(|| JsErrorBox::generic(ChromeError::NoChrome.to_string()))
}

/// `chrome.navigate(url)`：隐式当前实例（懒启动）；resolve undefined。
#[op2]
pub async fn op_chrome_navigate(
    state: Rc<RefCell<OpState>>,
    #[string] url: String,
) -> Result<(), JsErrorBox> {
    let mgr = chrome_mgr(&state.borrow())?;
    tokio::task::spawn_blocking(move || {
        let inst = mgr.ensure_active()?;
        mgr.navigate(inst, &url)
    })
    .await
    .map_err(|e| JsErrorBox::generic(format!("chrome: blocking pool: {e}")))?
    .map_err(|e| JsErrorBox::generic(e.to_string()))
}

/// `chrome.evaluate(expr)`：正常 resolve JSON 值；页面异常 → reject 带异常文本
/// （信封 kind 仍由胶水标 "chrome"）。
#[op2]
#[serde]
pub async fn op_chrome_evaluate(
    state: Rc<RefCell<OpState>>,
    #[string] expr: String,
) -> Result<serde_json::Value, JsErrorBox> {
    let mgr = chrome_mgr(&state.borrow())?;
    tokio::task::spawn_blocking(move || {
        let inst = mgr.ensure_active().map_err(|e| e.to_string())?;
        let out = mgr
            .evaluate(inst, &expr, RPC_DEADLINE)
            .map_err(|e| e.to_string())?;
        match out.exception {
            Some(exc) => Err(exc),
            None => Ok(out.value),
        }
    })
    .await
    .map_err(|e| JsErrorBox::generic(format!("chrome: blocking pool: {e}")))?
    .map_err(JsErrorBox::generic)
}

/// `chrome.printToPDF(opts?)`：opts 原样透传 Page.printToPDF params；resolve
/// Uint8Array（`#[buffer]` ToJsBuffer 通道，blob read_range 同形）。
#[op2]
#[buffer]
pub async fn op_chrome_print_pdf(
    state: Rc<RefCell<OpState>>,
    #[serde] opts: serde_json::Value,
) -> Result<Vec<u8>, JsErrorBox> {
    let mgr = chrome_mgr(&state.borrow())?;
    tokio::task::spawn_blocking(move || {
        let inst = mgr.ensure_active()?;
        mgr.print_to_pdf(inst, opts)
    })
    .await
    .map_err(|e| JsErrorBox::generic(format!("chrome: blocking pool: {e}")))?
    .map_err(|e| JsErrorBox::generic(e.to_string()))
}

/// `chrome.screenshot(opts?)`：opts 原样透传 Page.captureScreenshot params；
/// resolve PNG/JPEG Uint8Array。
#[op2]
#[buffer]
pub async fn op_chrome_screenshot(
    state: Rc<RefCell<OpState>>,
    #[serde] opts: serde_json::Value,
) -> Result<Vec<u8>, JsErrorBox> {
    let mgr = chrome_mgr(&state.borrow())?;
    tokio::task::spawn_blocking(move || {
        let inst = mgr.ensure_active()?;
        mgr.capture_screenshot(inst, opts)
    })
    .await
    .map_err(|e| JsErrorBox::generic(format!("chrome: blocking pool: {e}")))?
    .map_err(|e| JsErrorBox::generic(e.to_string()))
}

/// `chrome.setViewport(opts)`：opts 原样透传 Emulation.setDeviceMetricsOverride params。
#[op2]
pub async fn op_chrome_set_viewport(
    state: Rc<RefCell<OpState>>,
    #[serde] opts: serde_json::Value,
) -> Result<(), JsErrorBox> {
    let mgr = chrome_mgr(&state.borrow())?;
    tokio::task::spawn_blocking(move || {
        let inst = mgr.ensure_active()?;
        mgr.set_device_metrics(inst, opts)
    })
    .await
    .map_err(|e| JsErrorBox::generic(format!("chrome: blocking pool: {e}")))?
    .map_err(|e| JsErrorBox::generic(e.to_string()))
}

/// `chrome.setScriptExecutionDisabled(bool)`：会话级脚本开关（Emulation 域）。
#[op2]
pub async fn op_chrome_set_script_disabled(
    state: Rc<RefCell<OpState>>,
    disabled: bool,
) -> Result<(), JsErrorBox> {
    let mgr = chrome_mgr(&state.borrow())?;
    tokio::task::spawn_blocking(move || {
        let inst = mgr.ensure_active()?;
        mgr.set_script_execution_disabled(inst, disabled)
    })
    .await
    .map_err(|e| JsErrorBox::generic(format!("chrome: blocking pool: {e}")))?
    .map_err(|e| JsErrorBox::generic(e.to_string()))
}

// ===== 泵线程主体 =====

fn pump_main(
    core: Arc<Core>,
    rx: tokio::sync::mpsc::UnboundedReceiver<Cmd>,
    ready: std::sync::mpsc::SyncSender<Result<(), String>>,
) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("chrome pump runtime");
    let _ = ready.send(Ok(()));
    rt.block_on(pump_run(core, rx));
}

/// 泵循环：空闲停靠 = tokio mpsc recv（C5 纪律）。读写半均在此 runtime 上。
async fn pump_run(core: Arc<Core>, mut rx: tokio::sync::mpsc::UnboundedReceiver<Cmd>) {
    while let Some(cmd) = rx.recv().await {
        match cmd {
            Cmd::Start { inst, t, reply } => {
                let c = core.clone();
                tokio::spawn(async move {
                    let r = start_instance(c, inst, t).await;
                    let _ = reply.send(r);
                });
            }
            Cmd::Send { inst, msg } => {
                if let Err(e) = send_raw(&core, inst, &msg).await {
                    core.fail_instance(inst, ChromeError::Transport(e));
                }
            }
            Cmd::CloseTarget { inst } => {
                close_current(&core, inst).await;
            }
            Cmd::Die => break,
        }
    }
    shutdown_all(&core);
}

/// 注册读半/写半并启动 reader task（写半由泵循环独占）。WS 握手在此做（泵 runtime
/// 上下文内，tokio net 可用）。
async fn start_instance(core: Arc<Core>, inst: u64, t: TransportEnds) -> Result<(), String> {
    match t {
        #[cfg(unix)]
        TransportEnds::Pipe { read, write } => {
            let r = tokio::io::unix::AsyncFd::new(read).map_err(|e| e.to_string())?;
            let w = tokio::io::unix::AsyncFd::new(write).map_err(|e| e.to_string())?;
            core.writers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(inst, WriteHalf::Pipe(w));
            spawn_reader(core.clone(), inst, ReadHalf::Pipe(r));
        }
        TransportEnds::Port(url) => {
            use futures::StreamExt;
            let (ws, _) = tokio_tungstenite::connect_async(&url)
                .await
                .map_err(|e| format!("chrome: ws connect: {e}"))?;
            let (sink, stream) = ws.split();
            core.writers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(inst, WriteHalf::Port(sink));
            spawn_reader(core.clone(), inst, ReadHalf::Port(stream));
        }
    }
    Ok(())
}

/// reader task：泵送原始字节 → FrameBuffer → 逐条 dispatch。EOF/错误 = 传输死亡。
fn spawn_reader(core: Arc<Core>, inst: u64, mut read: ReadHalf) {
    tokio::spawn(async move {
        let mut fb = FrameBuffer::new(IN_FLIGHT_CAP);
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let r = read_chunk(&mut read, &mut buf).await;
            let Ok(Some(chunk)) = r else {
                break;
            };
            fb.feed(&chunk);
            let mut corrupt = false;
            loop {
                match fb.next_message() {
                    Ok(Some(msg)) => {
                        route_message(&core.slab, &msg);
                    }
                    Ok(None) => break,
                    Err(_) => {
                        corrupt = true;
                        break;
                    }
                }
            }
            if corrupt {
                break;
            }
        }
        core.fail_instance(inst, ChromeError::TargetClosed);
    });
}

/// 一次可喂字节。Pipe：read(2) 一段（None = EOF）；Port：一条完整 text 帧（补 NUL，
/// 归一化进同一 FrameBuffer）。
// buf 仅 unix Pipe 腿消费。
#[cfg_attr(not(unix), allow(unused_variables))]
async fn read_chunk(read: &mut ReadHalf, buf: &mut [u8]) -> Result<Option<Vec<u8>>, String> {
    match read {
        #[cfg(unix)]
        ReadHalf::Pipe(afd) => loop {
            let mut guard = afd.readable().await.map_err(|e| e.to_string())?;
            match guard.try_io(|inner| {
                let mut f = inner.get_ref();
                f.read(buf)
            }) {
                Ok(Ok(0)) => return Ok(None),
                Ok(Ok(n)) => return Ok(Some(buf[..n].to_vec())),
                Ok(Err(e)) => return Err(e.to_string()),
                Err(_) => continue,
            }
        },
        ReadHalf::Port(stream) => {
            use futures::StreamExt;
            loop {
                match stream.next().await {
                    None => return Ok(None),
                    Some(Err(e)) => return Err(e.to_string()),
                    Some(Ok(m)) => match m {
                        tokio_tungstenite::tungstenite::Message::Text(s) => {
                            let mut bytes = s.as_bytes().to_vec();
                            bytes.push(0);
                            return Ok(Some(bytes));
                        }
                        // Binary/Ping/Pong/Close：text 才是协议消息，其余继续取。
                        _ => continue,
                    },
                }
            }
        }
    }
}

/// 泵循环单写者：pipe 侧补 NUL 终止后 write_all；WS 侧直接 send text 帧。
/// 写半经 remove/insert 暂借（std Mutex 守卫绝不跨 await；单写者泵循环，安全）。
async fn send_raw(core: &Core, inst: u64, msg: &str) -> Result<(), String> {
    let mut w = core
        .writers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&inst)
        .ok_or_else(|| "chrome: target closed".to_string())?;
    let r = write_half(&mut w, msg).await;
    if r.is_ok() {
        core.writers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(inst, w);
    }
    r
}

/// 单次写操作上界：Chrome 存活但不读 fd3 时 pipe writable() 永不就绪，泵单写者
/// 会被拖死（shutdown_join 挂死）——超时即 Err → fail_instance 走既有 funnel 杀组解封。
const WRITE_DEADLINE: Duration = Duration::from_secs(30);

async fn write_half(w: &mut WriteHalf, msg: &str) -> Result<(), String> {
    match w {
        #[cfg(unix)]
        WriteHalf::Pipe(afd) => {
            let mut data = msg.as_bytes().to_vec();
            data.push(0);
            let t0 = Instant::now();
            while !data.is_empty() {
                let budget = WRITE_DEADLINE.saturating_sub(t0.elapsed());
                if budget.is_zero() {
                    return Err("chrome: pipe write timed out".into());
                }
                let mut guard = tokio::time::timeout(budget, afd.writable())
                    .await
                    .map_err(|_| "chrome: pipe write timed out".to_string())?
                    .map_err(|e| e.to_string())?;
                match guard.try_io(|inner| {
                    let mut f = inner.get_ref();
                    f.write(&data)
                }) {
                    Ok(Ok(0)) => return Err("chrome: pipe write returned 0".into()),
                    Ok(Ok(n)) => {
                        data.drain(..n);
                    }
                    Ok(Err(e)) => return Err(e.to_string()),
                    Err(_) => continue,
                }
            }
            Ok(())
        }
        WriteHalf::Port(sink) => {
            use futures::SinkExt;
            let send = sink.send(tokio_tungstenite::tungstenite::Message::text(
                msg.to_string(),
            ));
            tokio::time::timeout(WRITE_DEADLINE, send)
                .await
                .map_err(|_| "chrome: ws write timed out".to_string())?
                .map_err(|e| e.to_string())
        }
    }
}

/// 取消/失败三路 closeTarget（fire-and-forget：id=0，route 对未知 id 忽略）。
async fn close_current(core: &Core, inst: u64) {
    let target = {
        let map = core.instances.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&inst).and_then(|i| i.target.clone())
    };
    let Some(target) = target else { return };
    let msg = json!({
        "id": 0,
        "method": "Target.closeTarget",
        "params": { "targetId": target },
    });
    let _ = send_raw(core, inst, &msg.to_string()).await;
}

fn shutdown_all(core: &Core) {
    let dead: Vec<(u64, u32, PathBuf)> = {
        let mut map = core.instances.lock().unwrap_or_else(|e| e.into_inner());
        map.drain()
            .map(|(k, mut i)| {
                #[cfg(not(unix))]
                if let Some(mut c) = i.child.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                let _ = &mut i;
                (k, i.pid, core.profile_for(k))
            })
            .collect()
    };
    for (_, pid, profile) in dead {
        kill_group(pid);
        let _ = std::fs::remove_dir_all(profile);
    }
    core.writers
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    core.slab.resolve_all();
}

/// stderr 尾巴（诊断用，8KiB 上限；EOF 即线程退出）。
/// 仅 unix pipe 启动路径使用（Windows port 路径的 stderr 线程内联在启动函数里）。
#[cfg(unix)]
fn spawn_stderr_tail<R: std::io::Read + Send + 'static>(mut r: R, tail: Arc<Mutex<String>>) {
    let _ = std::thread::Builder::new()
        .name("oj-chrome-stderr".into())
        .spawn(move || {
            let mut buf = [0u8; 2048];
            loop {
                match r.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut t = tail.lock().unwrap_or_else(|e| e.into_inner());
                        t.push_str(&String::from_utf8_lossy(&buf[..n]));
                        let len = t.len();
                        if len > 8192 {
                            t.drain(..len - 8192);
                        }
                    }
                }
            }
        });
}

// ===== unix 原语（本文件全部 unsafe 集中区）=====

#[cfg(unix)]
mod unix_pipe {
    use std::fs::File;
    use std::io;
    use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};

    /// pipe(2) 双端（FD_CLOEXEC 兜底并发 spawn 泄漏；macOS 无 pipe2，用 pipe+fcntl）。
    pub(crate) fn pipe_pair() -> io::Result<(File, File)> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: pipe(2) 按签名填充读写两端 fd，失败返回 -1。
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        for fd in fds {
            // SAFETY: fcntl(F_SETFD, FD_CLOEXEC) 仅改本进程 fd 标志位。
            if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
                let e = io::Error::last_os_error();
                // SAFETY: close(2) 释放刚创建的 pipe 端。
                unsafe {
                    libc::close(fd);
                }
                return Err(e);
            }
        }
        // SAFETY: 两个 fd 均为 pipe(2) 新建合法 fd，所有权移交 File。
        Ok((unsafe { File::from_raw_fd(fds[0]) }, unsafe {
            File::from_raw_fd(fds[1])
        }))
    }

    /// pre_exec 回调体：把 (fd3 源, fd4 源) 转移到 Chrome 约定的 fd3/fd4 并清理全部
    /// 中间 fd。**必须先 F_DUPFD≥10 挪位再 dup2**——源 fd 号恰为 3/4 时直接 dup2+close
    /// 会自吞目标（真 Chrome 冒烟实测报 "Remote debugging pipe file descriptors are
    /// not open"）。函数体仅含 async-signal-safe 原语（fcntl/dup2/close）。
    pub(crate) fn child_dup2(read_fd: RawFd, write_fd: RawFd, extras: &[RawFd]) -> io::Result<()> {
        // SAFETY: fcntl(F_DUPFD, 10) 复制 fd 到 ≥10 的最小空位，仅 fd 表操作。
        let r = unsafe { libc::fcntl(read_fd, libc::F_DUPFD, 10) };
        if r < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: 同上。
        let w = unsafe { libc::fcntl(write_fd, libc::F_DUPFD, 10) };
        if w < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: close(2) 释放原 fd（原始描述符），全部为进程私有管道端。
        for fd in extras {
            unsafe {
                libc::close(*fd);
            }
        }
        // SAFETY: dup2(2) 把高位副本固定到 fd3（Chrome 读宿主命令）/fd4（Chrome 写协议
        // 消息）；dup2 清目标 fd 的 CLOEXEC，满足跨 exec 存活。
        if unsafe { libc::dup2(r, 3) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::dup2(w, 4) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: close 中间高位副本。
        unsafe {
            libc::close(r);
            libc::close(w);
        }
        Ok(())
    }

    /// AsyncFd 前置：置 O_NONBLOCK。
    pub(crate) fn set_nonblocking(file: &File) -> io::Result<()> {
        let fd = file.as_raw_fd();
        // SAFETY: fcntl(F_GETFL/F_SETFL) 仅查询/修改本进程 fd 状态标志。
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: 同上。
        if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "cdp_tests.rs"]
pub(crate) mod tests;

#[cfg(test)]
#[path = "cdp_cov_tests.rs"]
mod cov_tests;
