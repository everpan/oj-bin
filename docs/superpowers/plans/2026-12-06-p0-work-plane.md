# P0 Worker 执行体 + 探针框架 实施计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 交付 docs/18 P0：`new Worker` V8 isolate 池（work_pool）、任务级看门狗预算、bundles/ 约定、`oj probe runtime` 探针框架（probe-worker / probe-budget / probe-bundle）。

**Architecture:** 每个Worker = 独立 OS 线程 + own current_thread tokio runtime + own JsRuntime（从 `StableState` 派生，全套全局），主 isolate 经进程级 `WorkerManager`（Extras 注入，同 audit_store 模式）以拉取式消息（post resolve 首条回报 / recv 拉缓冲）跨线程投递——唤醒用无 waker 轮询退避（ffi.rs await_ffi 同款），slab 带字节预算与 FfiGuard 式取消。JS 面 `Worker` 类由 bootstrap ASCII 胶水 + ops 实现。

**Tech Stack:** deno_core 0.411（op2 / load_side_es_module_from_code / near-heap-limit）、tokio current_thread、serde_v8、clap。

**Spec:** `docs/superpowers/specs/2026-12-06-engine-inruntime-design.md`（§5.1/§5.2/§5.3/§5.9 + §3 红线）——契约（错误信封 kind、拉取式投递、spec 解析规则）在 spec 已冻结，本计划只落文件与签名。

## Global Constraints

- `bootstrap.js` 新增胶水必须 7-bit ASCII（守卫：`mod_tests.rs:7 bootstrap_js_is_7bit_ascii`）。
- 全部构建/测试 `--release`（禁 debug，CLAUDE.md）；测试禁固定 sleep，一律 deadline 有界轮询。
- 停靠原语：worker 线程空闲只许停靠在自身 current_thread runtime 的 await 上（tokio mpsc），禁 std mpsc recv/condvar（spec §5.1 停靠原语，评审 A/C5）。
- 一切 isolate 丢弃先跑有界兜底 event loop 轮（1s timeout，runtime.rs:164-168 纪律）。
- panic 路径**不补员**（评审 A/C3）；回收三件套 = discard 减员 + idle TTL + 换代清扫。
- 通道双闸默认值：`max_message_bytes` 128MiB、`max_slab_bytes` 256MiB、`max_workers` 2、`budget_ms` 30000、`idle_ttl_secs` 300（spec §5.1，不得改）。
- 版本 v0.1.149，CHANGELOG 小节已建——每 task 的用户可见行为随做随补条目，不另开版本。

## Review Focus

1. **大 ArrayBuffer 进小限额 worker**（单笔巨型分配是 runtime.rs:47-52 已登记的进程级边界）——期望：主侧 overweight 闸拦截，绝不触 worker 侧分配。→ Task 1 `post_over_budget_rejects` + Task 6 probe-worker overweight 腿。
2. **fire-and-forget 连发不 await**——期望：slab 在途预算超限即拒，进程内存有界。→ Task 1 `slab_cap_rejects_inflight_accumulation`。
3. **请求超时杀掉在途 post 的 awaiter**——期望：条目标记取消，worker 迟到回报 no-op 释放缓冲，RSS 不涨。→ Task 1 `cancelled_entry_completion_is_noop`。
4. **worker spec 写了扩展名 / 跨 dev-release**——期望：无扩展名解析双候选（dev 命中 .ts、release 命中 .js），`.ts` 字面量在 dist 下明确报错而非静默找不到。→ Task 3 `resolve_entry_candidates` 两腿。
5. **任务文件 budgetMs 写坏（非数字/负数）**——期望：静默忽略回落池级超时，不 panic 不报错（声明面是可选约定）。→ Task 4 `extract_budget_ms_ignores_garbage`。

---

### Task 1: work_plane 数据平面 —— WorkCfg / WorkPayload / WorkSlab / RecvBuffer

**Files:**
- Modify: `src/config.rs`（TaskPoolCfg 邻位，:1395 附近新增 `WorkCfg`；`Config`（:1522）加 `pub work: WorkCfg`，`#[serde(default)]`）
- Create: `src/bridge/work_pool.rs`（数据平面部分）
- Create: `src/bridge/work_pool_tests.rs`（`#[cfg(test)] #[path]` 挂法，同 task_pool.rs:913）
- Modify: `src/bridge/mod.rs`（`pub mod work_pool;`）

**Interfaces:**
- Produces（Task 2/3/6 依赖，签名冻结）：
  - `config::WorkCfg { max_workers: usize, budget_ms: u64, max_message_bytes: u64, max_slab_bytes: u64, idle_ttl_secs: u64 }`，`Default` = (2, 30000, 128MiB, 256MiB, 300)，serde 字段名 snake_case 直配 yaml。
  - `work_pool::WorkPayload { json: serde_json::Value, bytes: Option<Vec<u8>> }`
  - `work_pool::ErrorKind` 枚举：`Handler | Budget | Oom | Crashed | Terminated | Overweight | Busy`，`as_str()` 出 `"handler"|"budget"|"oom"|"crashed"|"terminated"|"overweight"|"busy"`（信封 kind 冻结字面量）。
  - `work_pool::ErrorEnvelope { kind: ErrorKind, message: String, data: Option<serde_json::Value> }` + `to_js(&self) -> serde_json::Value`（形状 `{error:true,kind,message,data?}`，spec §5.1 冻结）。
  - `work_pool::Outcome { json: Value, bytes: Option<Vec<u8>> } = WorkPayload` 别名也可——用 `pub type Reply = WorkPayload;`
  - `work_pool::WorkSlab::with_cap(cap_bytes: u64)`；`post(&self, payload: &WorkPayload) -> Result<u64, OverBudget>`（计字节：json 序列化长度 + bytes 长度；`OverBudget { limit: u64, got: u64 }`）；`complete(&self, seq: u64, result: Result<Reply, ErrorEnvelope>)`（已取消条目 = no-op 并释放字节；已取走 = no-op）；`mark_cancel(&self, seq: u64)`；`take(&self, seq: u64) -> Option<Result<Reply, ErrorEnvelope>>`；`in_flight_bytes(&self) -> u64`；`poll_done(&self, seq: u64) -> bool`。内部 `Mutex<SlabInner>`，`Slab` 用 `slab` crate 若已在树，否则 `HashMap<u64, Slot>`（查 Cargo.lock 定，勿新增依赖）。
  - `work_pool::RecvBuffer::with_cap(cap_bytes: u64)`；`push(&self, Reply) -> Result<(), OverBudget>`；`take(&self) -> Option<Reply>`；`close(&self)`（close 后 take 返 None 且 push 拒）。
  - `payload_len(&WorkPayload) -> u64`（JSON len + bytes len，单一事实，slab 与闸共用）。

- [ ] **Step 1: 写失败测试** `work_pool_tests.rs`：`post_over_budget_rejects`（cap=100，post 200 字节 → `OverBudget{limit:100,got:≥200}`）；`slab_cap_rejects_inflight_accumulation`（cap=300，连 post 两条 200 字节不 take → 第二条 OverBudget）；`cancelled_entry_completion_is_noop`（mark_cancel 后 complete 50 字节 → `in_flight_bytes` 归零、`take` 返 None）；`complete_then_take_roundtrip`（json+bytes 原样）；`recv_buffer_cap_and_close`。config 测试加进 `src/config_tests.rs`（存在则附，无则 `#[cfg(test)]` 就近）：yaml `work: {max_workers: 3}` 覆盖、缺省全默认。
- [ ] **Step 2: 跑测试确认失败** `cargo test --release -p only-js work_pool` → 编译错误（模块不存在）。
- [ ] **Step 3: 实现**：按上述签名；`payload_len` 用 `serde_json::to_vec(&json).len() as u64 + bytes.len`；OverBudget 判定先 bytes 后 json 一口拒（不部分收）。
- [ ] **Step 4: 跑测试通过** 同 Step 2 命令 → PASS。
- [ ] **Step 5: Commit** `feat(work): work_plane 数据平面——payload/envelope/slab 字节预算（v0.1.149 P0）`

### Task 2: WorkerManager + worker 线程（Rust 核心，无 JS 面）

**Files:**
- Modify: `src/bridge/work_pool.rs`（追加管理器与线程）
- Modify: `src/bridge/runtime.rs`（`RuntimePool::spawn` 主体抽出 `pub fn spawn_runtime(stable: &Arc<StableState>, inspect: bool, heap_limit: Option<usize>) -> JsRuntime`；`RuntimePool::spawn` 改为薄封装——行为不变）
- Modify: `src/bridge/mod.rs`（`impl Bridge { pub fn stable(&self) -> Arc<StableState> { self.pool.stable().clone() } }`）
- Test: `src/bridge/work_pool_tests.rs`

**Interfaces:**
- Consumes: Task 1 全部；`runtime::spawn_runtime`、`runtime::boot_runtime`（已有，runtime.rs:238）、`runtime::KillSwitch::spawn/arm/disarm`、`transpile::cached_transpile`、`module_loader::versioned_specifier`。
- Produces（Task 3/6 依赖）：
  - `pub type BridgeMake = Arc<dyn Fn() -> Bridge + Send + Sync>;`
  - `work_pool::WorkLimits { max_workers: usize, budget: Duration, max_message_bytes: u64, max_slab_bytes: u64, idle_ttl: Duration }` + `from_cfg(&WorkCfg, default_heap: Option<usize>) -> Self`。
  - `work_pool::WorkerManager`（`Send + Sync`）：
    - `new(make: BridgeMake, limits: WorkLimits) -> Arc<Self>`（注意：**不持 StableState**——worker 线程内 `(make)()` 得 Bridge → `bridge.stable()` 取，再 drop Bridge，避免 Extras 装配鸡生蛋）
    - `spawn(&self, entry: &Path) -> Result<u64, SpawnError>`（`SpawnError::EntryNotFound(String) | EntryCrashed(String)`；超 max_workers → `EntryCrashed("worker limit reached (live=N, max=M)")`——文案带存活数，spec 冻结）
    - `post(&self, id: u64, payload: WorkPayload, budget: Option<Duration>) -> Result<PostTicket, PostError>`
    - `recv(&self, id: u64) -> Result<RecvTicket, PostError>`
    - `terminate(&self, id: u64)`、`live(&self) -> usize`、`sweep_idle(&self)`、`sweep_generation(&self, gen: u64)`、`generation(&self) -> u64`（`bump_generation(&self)`）
    - `PostTicket::result(self) -> impl Future<Output = Result<Reply, ErrorEnvelope>>`；`RecvTicket::next(self) -> impl Future<Output = Result<Reply, ErrorEnvelope>>`——两者实现为**无 waker 轮询退避 future**（poll slab/recv-buffer 标志 → `Pending` 前先 `tokio::time::sleep(500µs)`（前 64 轮 `yield_now`），照抄 `ffi.rs:155-181 await_ffi` 骨架）；`Drop` = `mark_cancel`（FfiGuard 语义）。
    - `PostError::{Busy, Dead(ErrorEnvelope), Unknown, Overweight(ErrorEnvelope)}`；payload_len > limits.max_message_bytes → `Overweight(envelope kind=overweight)`；worker 死亡 → `Dead(死亡信封)`；处理中再 post → `Busy`。
  - worker 线程循环（唯一许可的算法伪码）：
    1. `spawn_runtime(&stable, false, Some(heap_limit))` + `install_heap_limit_callback`（fired → dead(kind=oom)）
    2. `stable.boot` Some 则 `boot_runtime`（KillSwitch 自臂 2s = `BOOT_TIMEOUT`）
    3. entry 装载照抄 `run_task`（mod.rs:920-948）：`cached_transpile` + `versioned_specifier` + `load_side_es_module_from_code`；装载期 KillSwitch 自臂 `limits.budget`（创建期同臂，评审 A/C4）；装载错 → dead(kind=crashed)
    4. loop（`tokio::select!` inbound `tokio::sync::mpsc` recv / shutdown Notify）——**mpsc 停靠即 C5 合规**
    5. 每条消息：置 `current_seq` 入 OpState inbox → `kill.arm(handle, budget)` → `execute_script("__ojWorkerDispatch(seq)")` + `run_event_loop` → `kill.disarm()`；fired → dead(kind=budget)（先 1s 有界兜底轮再 drop）
    6. 死亡路径（panic 用 `catch_unwind` 包整个 block_on）：广播 slab 在途条目 + recv close（信封 kind 按 oom/budget/crashed/terminated）→ 名额释放 → **线程退出，不补员**
    7. 空闲 TTL：inbound wait 带 `tokio::time::timeout(limits.idle_ttl)`，超时自尽（manager sweep 亦可，两者幂等）
- 换代/清扫：`WorkerEntry { id, generation, busy: AtomicBool, dead: AtomicBool, last_active: Instant, .. }`；`sweep_generation(gen)` terminate 空闲 + 标记忙者「消息边界 terminate」（dispatch 返回后自杀）。

- [ ] **Step 1: 写失败测试**（临时目录 fixture：`std::env::temp_dir()` + 进程 id + 原子计数，写 entry `.ts` 文件；make = `Arc::new(|| Bridge::new(InMemoryAccessor::new(), InMemoryKV::new()))`；断言一律 5s deadline 轮询）：
  - `spawn_reply_roundtrip`（entry 设 `onmessage = (e) => postMessage({echo: e.message.x})`；post {x:1} → Reply json.echo==1）
  - `post_twice_before_settle_is_busy`
  - `budget_kill_yields_kind_budget_and_frees_slot`（entry onmessage 死循环；budget=200ms；result → kind=budget；之后 `live()==0` 且 `spawn` 成功——名额已释放，不补员）
  - `entry_import_error_is_dead_at_spawn`（entry 语法错 → spawn 返 `EntryCrashed`）
  - `terminate_rejects_inflight_with_kind_terminated`
  - `overweight_rejected_at_post`
  - `sweep_idle_terminates_idle_worker`（idle_ttl=100ms，spawn 后不投递，轮询 `live()==0`）
  - `sweep_generation_keeps_current_kills_old`（gen1 spawn→bump→gen2 spawn→sweep_generation(2)→旧 id post → Dead(kind=terminated)、新 id 存活）
- [ ] **Step 2: 跑确认失败** `cargo test --release -p only-js work_pool` → 编译错。
- [ ] **Step 3: 实现**：按接口与循环伪码；`spawn_runtime` 抽取时 `RuntimePool::spawn` 行为逐字不变（diff 仅函数边界）。
- [ ] **Step 4: 全量回归** `cargo test --release -p only-js`（runtime/task_pool 既有测试不得红）。
- [ ] **Step 5: Commit** `feat(work): WorkerManager——isolate 线程池/拉取式消息/预算回收/换代清扫（v0.1.149 P0）`

### Task 3: JS 面 —— ops + bootstrap Worker 类 + spec 解析

**Files:**
- Modify: `src/bridge/work_pool.rs`（追加 `op_work_msg_take` / `op_work_reply` / `op_work_done_boundary`）
- Modify: `src/bridge/mod.rs`（extension! ops 表 :583 追加三个 op）
- Modify: `src/bridge/bootstrap.js`（尾部追加 Worker 胶水，ASCII）
- Modify: `src/bridge/module_loader.rs`（`pub fn resolve_worker_entry(shared: Option<&LoaderShared>, base_dir: &Path, spec: &str) -> Result<PathBuf, String>`：无扩展名 → 同目录 `.ts` 优先 `.js` 次之；带扩展名 → 逐字（dist 形态 `.ts` 不存在即明确报错，不做静默探测）；结果 `ensure_within(project_root)` 当 loader Some）
- Modify: `src/bridge/mod.rs` `Extras`（`pub work: Option<Arc<WorkerManager>>`，默认 None → `new Worker` 抛 `worker plane not configured`）
- Test: `src/bridge/work_pool_tests.rs`（JS 面）+ `src/bridge/module_loader_tests.rs`（resolve）

**Interfaces:**
- Consumes: Task 2 全部；bootstrap 既有 `import { op_* } from "ext:core/ops"` 模式。
- Produces:
  - ops：`op_worker_msg_take(seq: u32) -> Value`（读 OpState inbox；OpState 需持有 worker 侧 `Arc<Mutex<HashMap<u32, WorkPayload>>>`——worker 线程 spawn runtime 后 `op_state.borrow_mut().put(inbox)`）；`op_work_reply(seq: Option<u32>, #[serde] json: Value, #[buffer] bytes: Option<JsBuffer>)`（首条 → slab.complete，后续 → recv_buffer.push，皆经 manager 共享 Arc——OpState 亦置 `Arc<WorkerManager>`）；`#[buffer]` 只认 Uint8Array（stream.rs:237 先例，ArrayBuffer 由胶水转换）。
  - bootstrap 胶水（ASCII，模式照 `sql.parse` 段）：
    `globalThis.__ojWorker = { seq: null, onmessage: null }`；`__ojWorkerDispatch(seq)` = take → `await globalThis.__ojWorker.onmessage({message, bytes})`；`globalThis.postMessage = (message, bytes) => op_work_reply(__ojWorker.seq, message, bytes)`（非 worker isolate 调用 → `__ojWorker.seq` null → op 返回错误信封文案 `postMessage outside worker message handling`）。
    `globalThis.Worker` 类：`constructor(spec, opts)` → 基准目录 = **当前模块目录**（实现锚点：`op_work_new` 从 `ReqState`/`ModuleCtx` 取当前模块 dir——两处候选实现时核实 `ModuleCtx`（mod.rs:157）与 `RequestInfo` 字段，取运行路径真实携带者，勿发明）；调 manager.spawn → 包 `id` 为 opaque 句柄存 OpState `HashMap<u32, u64>` → 返回 JS Worker 对象（`post/recv/terminate` 方法 + `onerror` 存槽）。`post(msg, opts)` = `op_work_post`（返回 `{ok,reply}` 或 `{ok:false,error}`）→ Promise resolve/reject 信封；`recv()` 同型。**堆上限缺省**：`op_work_new` 读 `StableState.js_heap_limit`（缺省 256MiB），<32MiB → 同步抛（文案 `worker heapLimitBytes below minimum (32MiB)`）。
  - 错误信封到 JS：ops 一律返回 `Value`（不抛），胶水按 `ok` 分流 reject——reject 值 = `error` 信封对象（kind 不可改名）。
- [ ] **Step 1: 写失败测试**：`resolve_entry_candidates`（module_loader_tests：同目录两文件 .ts/.js → .ts 胜；只有 .js → .js；spec 带 `.ts` 且文件不存在 → Err 含字面名）；JS 面测试（work_pool_tests 追加，走 `Bridge` 带 `Extras.work` + temp entry）：`js_worker_roundtrip`（`new Worker("./w")` + `await w.post({x:2})` → 2）；`js_worker_rejects_with_kind`（死循环 entry → await 断言 reject.kind=="budget"）；`worker_unconfigured_throws`（Extras.work=None → constructor 抛含 `worker plane not configured`）；`bytes_roundtrip`（post bytes Uint8Array → worker onmessage e.bytes 是 Uint8Array 且逐字节相等，reply bytes 回传）。
- [ ] **Step 2: 跑确认失败**。
- [ ] **Step 3: 实现**：胶水 ASCII 自查跑 `bootstrap_js_is_7bit_ascii`。
- [ ] **Step 4: 全量回归**（ASCII 守卫 + 既有 bootstrap 测试）。
- [ ] **Step 5: Commit** `feat(work): JS Worker 面——ops/胶水/无扩展名 spec 解析（v0.1.149 P0）`

### Task 4: TaskEntry budget（REQ-U6）

**Files:**
- Modify: `src/bridge/task_pool.rs`（`TaskEntry` 加 `pub budget_ms: Option<u64>` + `with_budget`；`snapshot()` 四元组 `(want, status, path, budget_ms)`；`worker_main` 消费点 :777 改 `budget.map_or(self.timeout, Duration::from_millis)`）
- Modify: `oj/src/tasks.rs`（`pub fn extract_budget_ms(src: &str) -> Option<u64>`）
- Modify: TaskEntry::long 调用点（grep `TaskEntry::long`，serve_cmd/app.rs 装配处接 `extract_budget_ms`——读文件源码后 upsert）
- Test: `oj/src/tasks_tests.rs`（或就近 `#[cfg(test)]`）、`src/bridge/task_pool_tests.rs`

**Interfaces:**
- Produces: `extract_budget_ms`（识别 `export const budgetMs = 180000` 整数形态；非数字/负数/缺失 → None；测试钉 garbage 腿）；snapshot 四元组（编译错误强制更新全部消费点）。
- [ ] **Step 1: 失败测试**：`extract_budget_ms`（命中/缺失/`budgetMs = "x"` 字符串值 → None/负数 → None）；`snapshot_carries_budget`（更新既有 snapshot 测试）；`budget_overrides_pool_timeout`（entry budget_ms=100，loop_body `await new Promise(()=>{})`，池 timeout 5s → 5s deadline 内注册表 Failed 且 error 含 `timeout (100ms)`）。
- [ ] **Step 2: 跑确认失败** `cargo test --release -p oj extract_budget` + `-p only-js budget`。
- [ ] **Step 3: 实现**。
- [ ] **Step 4: 回归** 两包测试。
- [ ] **Step 5: Commit** `feat(tasks): 任务级看门狗预算 budgetMs（REQ-U6，v0.1.149 P0）`

### Task 5: bundles/ 扫描排除

**Files:**
- Modify: `oj/src/tasks.rs` `walk_ts_js`（跳过名为 `bundles` 的目录）
- Modify: `src/bridge/module_scan.rs`（目录遍历同款跳过——读文件后落在其实际遍历点）
- Test: `oj/src/tasks.rs` 就近测试；`src/bridge/module_scan_tests.rs`（存在则附）

**Interfaces:** 无新接口；行为 = 任何扫描不把 `bundles/` 下文件当任务/业务模块。
- [ ] **Step 1: 失败测试**：temp 树 `tasks_root/bundles/x_task.ts` + `tasks_root/real_task.ts` → scan 只出 `real`；module_scan 同型。
- [ ] **Step 2: 跑确认失败**。 **Step 3: 实现**（遍历循环一处 `entry.file_name() == "bundles" → continue`）。 **Step 4: 回归**。 **Step 5: Commit** `feat(bundles): bundles/ 目录扫描排除（REQ-U1 约定，v0.1.149 P0）`

### Task 6: `oj probe runtime` —— 探针框架 + 三个探针

**Files:**
- Modify: `oj/src/args.rs`（`Command::Probe(ProbeArgs)` :241 + `Commands::Probe` :327 + `ProbeArgs { probes: Vec<String>, #[arg(long)] format: Option<String> /*human|json*/, #[arg(long = "allow-missing")] allow_missing: Vec<String> }`）
- Modify: `oj/src/main.rs`（分发 :18 match 追加，照 `Command::Exec` 返 i32 模式）
- Create: `oj/src/probe_cmd.rs` + `oj/src/probe_cmd_tests.rs`
- Test: `oj/src/args_tests.rs`（解析腿）

**Interfaces:**
- Consumes: Task 2/3（probe-worker）、Task 4（probe-budget）、Task 5（probe-bundle 用临时目录自合成，不依赖）。
- Produces（CI 契约，spec §5.9 冻结）：
  - `oj probe runtime [probe-name...] [--format human|json] [--allow-missing <probe>...]`
  - 退出码 0/1/3（全过/任一 fail/任一未豁免 skip）；json stdout 一行：`{"results":[{"probe":str,"verdict":"pass|fail|skip","metrics":{...},"detail":str}],"summary":{"pass":n,"fail":n,"skip":n}}`——键名冻结。
  - `ProbeOutcome { verdict, metrics: serde_json::Value, detail: String }`；`type ProbeFn = fn() -> ProbeOutcome`；registry `pub fn probe_defs() -> Vec<(&'static str, ProbeFn)>`（bundle/worker/budget）；未知 probe 名 → Err（clap error exit 2 语义）。
  - probe-bundle：temp 目录合成 3MB ESM（`export const boom = () => 42` + 注释填充），exec_ext.rs 的 Bridge+loader 装配先例跑 import 断言 → metrics `{bytes, cold_load_ms}`，verdict=pass 当功能通过（耗时只记不判）。
  - probe-worker：temp entry（echo / 死循环两文件）+ `WorkerManager`（InMemory make）→ 腿：roundtrip / budget(kind 断言) / overweight 拒 / 死后名额释放；任一腿败 → fail + detail 列明。
  - probe-budget：temp 任务文件（`budgetMs = 100` + 死等 loop_body）+ 1-worker TaskPool → 有界轮询注册表 Failed 含 `timeout (100ms)`。
  - 全部腿**裸跑**（InMemory 后端，无 config/插件——spec 环境依赖列）。
- [ ] **Step 1: 失败测试**（probe_cmd_tests）：`exit_code_mapping`（全 pass→0；一 fail→1；一 skip 未豁免→3；skip 被 allow-missing→0）；`json_schema_keys_frozen`（results[].probe/verdict/metrics/detail + summary 三键逐字）；`unknown_probe_name_errors`；`probe_worker_roundtrip_leg_passes`、`probe_budget_fails_fast_leg_passes`、`probe_bundle_import_passes`（直接调 ProbeFn）；args 解析：`probe runtime --format json worker`。
- [ ] **Step 2: 跑确认失败** `cargo test --release -p oj probe`。
- [ ] **Step 3: 实现** probe_cmd.rs + 三个 ProbeFn + args/main 接线。
- [ ] **Step 4: 真机冒烟**：`cargo xtask build && ./bin/oj probe runtime`（human 输出三行 pass + exit 0）与 `./bin/oj probe runtime --format json`（单行 JSON）。
- [ ] **Step 5: Commit** `feat(probe): oj probe runtime——bundle/worker/budget 探针与 CI 契约（REQ-U8，v0.1.149 P0）`

### Task 7: 收口——门禁与 CHANGELOG

- [ ] `cargo fmt` + `cargo clippy --release --workspace --all-targets -- -D warnings` 零告警。
- [ ] `cargo test --release --workspace` 全绿（`set -o pipefail` 接管道；不并发两跑）。
- [ ] CHANGELOG v0.1.149 小节按实际落地修订（探针名/配置键/错误文案逐条）。
- [ ] Commit `chore(v0.1.149): P0 收口——fmt/clippy/全量测试/CHANGELOG`
