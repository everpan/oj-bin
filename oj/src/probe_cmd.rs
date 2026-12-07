//! `oj probe runtime`（REQ-U8，v0.1.149 P0）：运行期能力探针子命令。
//!
//! CI 契约（spec §5.9 冻结）：退出码 0 = 全过 / 1 = 任一 fail / **3 = 任一 skip 且
//! 未被 `--allow-missing` 豁免**（clap 参数错误占 2，错开）；`--format json` 时
//! stdout **一行**：`{"results":[{"probe":..,"verdict":..,"metrics":{..},"detail":..}],
//! "summary":{"pass":n,"fail":n,"skip":n}}`——键名冻结，metrics 内键随探针演进不冻结。
//!
//! P0 三探针全部**裸跑**（无 config、无插件、无后端，InMemory make；临时目录合成
//! 输入，跑完尽力清理）。skip 机制本任务只做管道（未来 probe-channel / probe-cdp
//! 这类环境依赖探针用）。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use deno_core::PollEventLoopOptions;
use only_js::bridge::blob::registry_with_default;
use only_js::bridge::cdp::{ChromeCfg, ChromeManager, find_chrome};
use only_js::bridge::task_pool::{TaskEntry, TaskEventLog, TaskPool, TaskRegistry, TaskStatus};
use only_js::bridge::work_pool::{
    BridgeMake, ErrorKind, PostError, WorkLimits, WorkPayload, WorkerManager,
};
use only_js::bridge::{
    Bridge, Extras, InMemoryAccessor, InMemoryKV, LoaderShared, LocalBlob, SchemaRegistry,
    heap_guard_fired, spawn_runtime, versioned_specifier,
};
use only_js::config::WorkCfg;

use crate::args::ProbeArgs;

// ===== 探针框架 =====

/// 探针结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Fail,
    Skip,
}

impl Verdict {
    /// json verdict 字面量（契约冻结：pass|fail|skip）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Skip => "skip",
        }
    }
}

/// 单探针结论：verdict + 量测值（键随探针演进）+ 人读一句话。
#[derive(Debug, Clone)]
pub struct ProbeOutcome {
    pub verdict: Verdict,
    pub metrics: serde_json::Value,
    pub detail: String,
}

impl ProbeOutcome {
    fn pass(metrics: serde_json::Value, detail: impl Into<String>) -> Self {
        Self {
            verdict: Verdict::Pass,
            metrics,
            detail: detail.into(),
        }
    }

    fn fail(metrics: serde_json::Value, detail: impl Into<String>) -> Self {
        Self {
            verdict: Verdict::Fail,
            metrics,
            detail: detail.into(),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))] // T3 注册 probe-cdp 后解除
    fn skip(metrics: serde_json::Value, detail: impl Into<String>) -> Self {
        Self {
            verdict: Verdict::Skip,
            metrics,
            detail: detail.into(),
        }
    }
}

/// 探针本体：同步裸跑（内部自建 current_thread runtime / 自管线程），不依赖
/// config；腿内 assert 只作挂死护栏——panic 经 off_runtime 收敛为 fail verdict，
/// 绝不外抛契约外退码。
pub type ProbeFn = fn() -> ProbeOutcome;

/// 探针注册表（顺序即全量运行的呈现顺序）。
pub fn probe_defs() -> Vec<(&'static str, ProbeFn)> {
    vec![
        ("bundle", probe_bundle as ProbeFn),
        ("worker", probe_worker as ProbeFn),
        ("budget", probe_budget as ProbeFn),
        ("nodecompat", probe_nodecompat as ProbeFn),
        ("wasm", probe_wasm as ProbeFn),
        ("channel", probe_channel as ProbeFn),
    ]
}

/// requested 校验：未注册名 → Err（main 层映射 exit 2，clap 参数错误语义）。
/// 空 = 全量，合法。
pub fn validate_requested(
    defs: &[(&'static str, ProbeFn)],
    requested: &[String],
) -> Result<(), String> {
    let unknown: Vec<&str> = requested
        .iter()
        .filter(|r| !defs.iter().any(|(n, _)| n == r))
        .map(String::as_str)
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    Err(format!(
        "未知探针 {}（可用：{}）",
        unknown.join(", "),
        defs.iter().map(|(n, _)| *n).collect::<Vec<_>>().join(", ")
    ))
}

/// runner（纯函数，注入 defs 便于测）：跑探针 → (退出码, 输出)。
/// format = "json" → stdout 单行（键名冻结）；其余按 human 排版。
/// 未知名已由 [`validate_requested`] 拦在入口；此处按请求序取已注册者（去重）。
pub fn run_defs(
    defs: &[(&'static str, ProbeFn)],
    requested: &[String],
    allow_missing: &[String],
    format: &str,
) -> (i32, String) {
    let chosen: Vec<(&'static str, ProbeFn)> = if requested.is_empty() {
        defs.iter().map(|(n, f)| (*n, *f)).collect()
    } else {
        let mut out: Vec<(&'static str, ProbeFn)> = Vec::new();
        for r in requested {
            if let Some((n, f)) = defs.iter().find(|(dn, _)| dn == r)
                && !out.iter().any(|(on, _)| on == n)
            {
                out.push((*n, *f));
            }
        }
        out
    };
    let mut results = Vec::with_capacity(chosen.len());
    let (mut npass, mut nfail, mut nskip) = (0usize, 0usize, 0usize);
    for (name, f) in &chosen {
        let o = f();
        match o.verdict {
            Verdict::Pass => npass += 1,
            Verdict::Fail => nfail += 1,
            Verdict::Skip => nskip += 1,
        }
        results.push(serde_json::json!({
            "probe": name,
            "verdict": o.verdict.as_str(),
            "metrics": o.metrics,
            "detail": o.detail,
        }));
    }
    // 豁免的 skip 不触发退出码 3，但结果仍如实报 skip。
    let exempted = results
        .iter()
        .filter(|r| r["verdict"] == "skip")
        .filter(|r| {
            allow_missing
                .iter()
                .any(|a| Some(a.as_str()) == r["probe"].as_str())
        })
        .count();
    let code = if nfail > 0 {
        1
    } else if nskip > exempted {
        3
    } else {
        0
    };
    let out = if format == "json" {
        serde_json::to_string(&serde_json::json!({
            "results": results,
            "summary": { "pass": npass, "fail": nfail, "skip": nskip },
        }))
        .expect("probe json serialize")
    } else {
        let mut lines = Vec::with_capacity(results.len());
        for (name, _) in &chosen {
            let r = &results[lines.len()];
            let verdict = r["verdict"].as_str().unwrap_or("?");
            let detail = r["detail"].as_str().unwrap_or("");
            lines.push(format!(
                "{:<8} {:<6} {}; metrics {}",
                name, verdict, detail, r["metrics"]
            ));
        }
        lines.push(format!("summary: pass={npass} fail={nfail} skip={nskip}"));
        lines.join("\n")
    };
    (code, out)
}

/// 入口：校验（未知名 / 非法 format → Err，main 映射 exit 2）→ 跑探针 → stdout。
#[allow(clippy::print_stdout)]
pub fn run(a: ProbeArgs) -> Result<i32, String> {
    let defs = probe_defs();
    validate_requested(&defs, &a.probes)?;
    let format = a.format.as_deref().unwrap_or("human");
    if format != "human" && format != "json" {
        // main 层统一加 "oj probe: " 前缀，这里不再重复。
        return Err(format!("--format 仅支持 human|json，得到 {format:?}"));
    }
    let (code, out) = run_defs(&defs, &a.probes, &a.allow_missing, format);
    println!("{out}");
    Ok(code)
}

// ===== 探针公共件 =====

/// 临时目录（进程 id + 探针名 + 原子计数；并行互不踩踏），先清残再建。
fn probe_dir(name: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let d = std::env::temp_dir().join(format!(
        "oj-probe-{name}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("mkdir probe dir");
    d
}

/// 探针自管 current_thread runtime（JsRuntime !Send；worker/task 线程各自建 rt）。
fn probe_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("probe tokio runtime")
}

/// 结果不落定 5s 上界（仓库纪律：禁固定 sleep 当同步；探针自带 deadline 不挂死）。
async fn within_5s<F: std::future::Future>(fut: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(5), fut)
        .await
        .expect("probe leg did not settle within 5s")
}

/// 探针体跑在专用 OS 线程上：main 是 `#[tokio::main]`，run_command 在 runtime
/// worker 线程分发，探针内部自建 runtime + block_on 会被「Cannot start a runtime
/// from within a runtime」拒——线程隔离（与 exec_cmd 的 oj-exec 线程同型）。
/// 线程内 panic（含腿内 deadline assert / post 挂死护栏）在此收敛为 Err → fail
/// verdict，绝不外抛为契约外退码（exit 101）。
fn off_runtime<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    let h = std::thread::Builder::new()
        .name("oj-probe".into())
        .spawn(f)
        .map_err(|e| format!("spawn probe thread: {e}"))?;
    // join 的 Err 即线程 panic 的 payload（catch_unwind 语义由 std 线程边界内建）。
    h.join().map_err(|payload| {
        let msg = if let Some(s) = payload.downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = payload.downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string payload".to_string()
        };
        format!("probe panicked: {msg}")
    })
}

/// off_runtime 的有界版（进程/外部系统类探针防挂死；真腿成立时等价 off_runtime）。
/// 超时线程不 join（登记：探针 fail 即 CI 红，泄漏线程随进程退出收场——挂死进程
/// 本身就是 fail 证据，不赌线程能被回收）。
#[cfg_attr(not(test), allow(dead_code))] // T3 注册 probe-cdp 后解除
fn off_runtime_deadline<T: Send + 'static>(
    secs: u64,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("oj-probe-bounded".into())
        .spawn(move || {
            let _ = tx.send(f());
        })
        .map_err(|e| format!("spawn probe thread: {e}"))?;
    rx.recv_timeout(Duration::from_secs(secs))
        .map_err(|_| format!("probe leg did not settle within {secs}s"))
}

/// temp 目录清理守卫（含 unwind 路径）：作用域结束 / panic 均尽力 remove_dir_all。
struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// InMemory Bridge 工厂（裸跑核心：无 config/插件/后端）。
fn inmemory_make() -> BridgeMake {
    Arc::new(|| {
        Bridge::new(
            Arc::new(InMemoryAccessor::new()),
            Arc::new(InMemoryKV::new()),
        )
    })
}

/// 带模块加载器的 InMemory Bridge 工厂（import 动态模块的探针用；
/// project_root = 探针临时目录）。
fn loader_make(root: PathBuf, ts: bool) -> BridgeMake {
    Arc::new(move || {
        Bridge::with_dbs_and_loader(
            HashMap::new(),
            Arc::new(InMemoryKV::new()),
            SchemaRegistry::new(),
            false,
            Some(Arc::new(LoaderShared {
                project_root: root.clone(),
                ts,
            })),
            Extras::default(),
        )
    })
}

// ===== probe-bundle：单文件大体积 ESM 的冷加载 =====

fn probe_bundle() -> ProbeOutcome {
    let r = off_runtime(|| {
        let tmp = probe_dir("bundle");
        let _g = TempDirGuard(tmp.clone());
        let file = tmp.join("bundle.js");
        bundle_leg(&tmp, &file)
    });
    match r {
        Err(e) => ProbeOutcome::fail(serde_json::json!({}), e),
        Ok(Ok((bytes, cold_ms))) => ProbeOutcome::pass(
            serde_json::json!({ "bytes": bytes, "cold_load_ms": cold_ms }),
            format!(
                "≥3MB 单文件 ESM import 断言 boom()===42（cold_load_ms={cold_ms}，耗时只记不判）"
            ),
        ),
        Ok(Err((bytes, e))) => ProbeOutcome::fail(serde_json::json!({ "bytes": bytes }), e),
    }
}

/// 腿：合成 ≥3MB 注释填充的单文件 ESM（运行时生成填充，不塞进 Rust 源码字符串）
/// → loader Bridge 跑 `await import` 断言 `boom()===42`。Ok((bytes, cold_ms))。
fn bundle_leg(root: &std::path::Path, file: &std::path::Path) -> Result<(u64, u64), (u64, String)> {
    let mut src = String::from("export const boom = () => 42;\n");
    let line = format!("// {}\n", "-".repeat(96));
    while src.len() < 3 * 1024 * 1024 {
        src.push_str(&line);
    }
    let bytes = src.len() as u64;
    if let Err(e) = std::fs::write(file, &src) {
        return Err((bytes, format!("write bundle: {e}")));
    }
    let make = loader_make(root.to_path_buf(), false);
    let rt = probe_runtime();
    let t0 = Instant::now();
    let r = rt.block_on(async {
        let b = make();
        let spec = versioned_specifier(file).map_err(|e| format!("specifier: {e}"))?;
        let code = format!(
            "(async () => {{ const m = await import(\"{spec}\"); json.ok({{ v: m.boom() }}); }})\
             ().catch((e) => json.fail(1, String(e && e.message || e)));"
        );
        let cap = b.run(&code).await.map_err(|e| e.to_string())?;
        let v: serde_json::Value =
            serde_json::from_slice(&cap.body).map_err(|e| format!("envelope: {e}"))?;
        if v["code"] != 0 {
            return Err(format!("bundle import: {}", v["msg"]));
        }
        if v["data"]["v"] != 42 {
            return Err(format!("boom() != 42: {}", v["data"]));
        }
        Ok(())
    });
    let cold_ms = t0.elapsed().as_millis() as u64;
    drop(rt);
    r.map(|()| (bytes, cold_ms)).map_err(|e| (bytes, e))
}

// ===== probe-worker：worker isolate 执行体六腿 =====

/// 原 4 腿（roundtrip / budget / overweight 拒 / 死后名额释放）：抽成独立函数——
/// probe_worker（ProbeFn）与 probe_worker_legs_pass（不串 T6 新腿、保持秒级）共用。
/// 返回 (败腿名列表, budget 腿实测毫秒, 名额归零观测值)。
#[allow(clippy::too_many_lines)]
fn worker_base_legs() -> Result<(Vec<&'static str>, u64, usize), String> {
    let tmp = probe_dir("worker");
    let _g = TempDirGuard(tmp.clone());
    let echo = tmp.join("echo.js");
    let hang = tmp.join("hang.js");
    std::fs::write(
        &echo,
        "globalThis.onmessage = (e) => { postMessage({ echo: e.message.x }); };\n",
    )
    .map_err(|e| format!("write echo entry: {e}"))?;
    std::fs::write(&hang, "globalThis.onmessage = () => { for (;;) {} };\n")
        .map_err(|e| format!("write hang entry: {e}"))?;

    let make = inmemory_make();
    // 主 manager：默认 limits，但 max_workers 钳到 1——「死后名额释放」腿只有
    // 在并发上限 1 时才有证明力（>1 时 spawn 成功不能区分名额是否真释放）。
    let mut limits = WorkLimits::from_cfg(&WorkCfg::default(), None);
    limits.max_workers = 1;
    let mgr = WorkerManager::new(make.clone(), limits);
    // 小消息上限的第二个 manager：overweight 拒绝腿。
    let small = WorkerManager::new(
        make,
        WorkLimits {
            max_message_bytes: 16,
            ..WorkLimits::from_cfg(&WorkCfg::default(), None)
        },
    );
    let rt = probe_runtime();
    let legs = rt.block_on(async {
        let mut failed: Vec<&'static str> = Vec::new();
        // 腿 1 roundtrip：echo 往返。
        let mut budget_ms = 0u64;
        match mgr.spawn(&echo, None) {
            Ok(id) => {
                let payload = WorkPayload {
                    json: serde_json::json!({ "x": 1 }),
                    bytes: None,
                };
                match mgr.post(id, payload, None) {
                    Ok(ticket) => match within_5s(ticket.result()).await {
                        Ok(reply) if reply.json["echo"] == 1 => {}
                        _ => failed.push("roundtrip"),
                    },
                    Err(_) => failed.push("roundtrip: post 拒"),
                }
                mgr.terminate(id);
            }
            Err(_) => failed.push("roundtrip: spawn"),
        }
        // 腿 2 budget：死循环 entry 按 300ms 任务级预算杀，信封 kind=budget。
        match mgr.spawn(&hang, None) {
            Ok(id) => {
                let t0 = Instant::now();
                let payload = WorkPayload {
                    json: serde_json::Value::Null,
                    bytes: None,
                };
                match mgr.post(id, payload, Some(Duration::from_millis(300))) {
                    Ok(ticket) => match within_5s(ticket.result()).await {
                        Err(env) if env.kind == ErrorKind::Budget => {
                            budget_ms = t0.elapsed().as_millis() as u64;
                        }
                        _ => failed.push("budget(kind!=budget)"),
                    },
                    Err(_) => failed.push("budget: post 拒"),
                }
                mgr.terminate(id);
            }
            Err(_) => failed.push("budget: spawn"),
        }
        // 腿 3 overweight：100 字节载荷 > 16 字节上限 → post 拒 Overweight。
        match small.spawn(&echo, None) {
            Ok(id) => {
                let big = WorkPayload {
                    json: serde_json::Value::Null,
                    bytes: Some(vec![0u8; 100]),
                };
                match small.post(id, big, None) {
                    Err(PostError::Overweight(env)) if env.kind == ErrorKind::Overweight => {}
                    _ => failed.push("overweight(未被拒)"),
                }
                small.terminate(id);
            }
            Err(_) => failed.push("overweight: spawn"),
        }
        // 腿 4 死后名额释放：budget 腿杀掉的 worker 名额归零（deadline 轮询），
        // 同 manager 再 spawn 成功。live_after 钉在轮询点（respawn 只为证明名额
        // 可再取用，随后 terminate 收场）。
        let deadline = Instant::now() + Duration::from_secs(5);
        while mgr.live() > 0 {
            assert!(
                Instant::now() < deadline,
                "probe: worker slot not freed within 5s"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let live_after = mgr.live();
        if let Ok(id) = mgr.spawn(&echo, None) {
            mgr.terminate(id);
        } else {
            failed.push("reslot: respawn 失败");
        }
        (failed, budget_ms, live_after)
    });
    mgr.shutdown_join();
    small.shutdown_join();
    drop(rt);
    Ok(legs)
}

/// 腿 5 OOM 回收（spec §5.1 冻结验收，v0.1.150 P1a T6）：64MiB heap worker 投递
/// ~200MiB 逻辑体积的**逐笔小分配**爬升（每步一个新数组对象，不赌单笔巨型分配——
/// runtime.rs 已知边界：单个 > 限额的分配可能 FatalProcessOutOfMemory）→
/// near-heap-limit 回调 terminate → 工单落 Err(kind=oom) → isolate 丢弃、名额
/// 释放 → 同 manager 再 spawn 成功。主进程存活 = 本腿返回本身（panic 即 fail）。
fn worker_oom_leg() -> Result<(), String> {
    let tmp = probe_dir("worker-oom");
    let _g = TempDirGuard(tmp.clone());
    let bloat = tmp.join("bloat.js");
    std::fs::write(
        &bloat,
        "globalThis.onmessage = () => { const a = []; for (let i = 0; i < 5000000; i++) { a.push([i, i + 1]); } postMessage({ len: a.length }); };\n",
    )
    .map_err(|e| format!("write bloat entry: {e}"))?;
    let echo = tmp.join("echo.js");
    std::fs::write(
        &echo,
        "globalThis.onmessage = (e) => { postMessage({ echo: e.message.x }); };\n",
    )
    .map_err(|e| format!("write echo entry: {e}"))?;
    let mut limits = WorkLimits::from_cfg(&WorkCfg::default(), None);
    // 名额上限 1：「再 spawn 成功」才是名额已释放的证明。
    limits.max_workers = 1;
    let mgr = WorkerManager::new(inmemory_make(), limits);
    let rt = probe_runtime();
    let mut outcome = rt.block_on(async {
        let id = mgr
            .spawn(&bloat, Some(64 * 1024 * 1024))
            .map_err(|e| format!("spawn: {e}"))?;
        let payload = WorkPayload {
            json: serde_json::json!({ "x": 0 }),
            bytes: None,
        };
        // 10s per-post 预算兜底：OOM 未及触发时以 kind=budget 显式失败（不悬挂）。
        let ticket = mgr
            .post(id, payload, Some(Duration::from_secs(10)))
            .map_err(|e| format!("post: {e}"))?;
        let env = match within_5s(ticket.result()).await {
            Err(env) => env,
            Ok(reply) => return Err(format!("expected oom envelope, got ok: {:?}", reply.json)),
        };
        if env.kind != ErrorKind::Oom {
            return Err(format!("kind != oom: {env:?}"));
        }
        Ok(())
    });
    // isolate 丢弃 → 名额释放（deadline 轮询）；同 manager 再 spawn 成功。
    let deadline = Instant::now() + Duration::from_secs(5);
    while mgr.live() > 0 {
        if Instant::now() >= deadline {
            outcome = Err("oom slot not freed within 5s".into());
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    if outcome.is_ok() {
        match mgr.spawn(&echo, None) {
            Ok(id) => mgr.terminate(id),
            Err(e) => outcome = Err(format!("respawn after oom: {e}")),
        }
    }
    mgr.shutdown_join();
    drop(rt);
    outcome
}

/// 腿 6 主 loop 延迟（spec §5.1 冻结验收）：10s 紧死循环 worker（per-post budget
/// 15s 兜底）独占自己的线程与 isolate 期间，探针自身 runtime 以 20ms 间隔 tick 计
/// 最大 tick 延迟——worker 忙不得拖慢主 loop；10s 后 terminate 收场。返回
/// max_tick_ms（verdict 判据 max_tick_ms < 500 由 probe_worker / 直调测试裁定）。
fn worker_latency_leg() -> Result<u64, String> {
    let tmp = probe_dir("worker-latency");
    let _g = TempDirGuard(tmp.clone());
    let hang = tmp.join("hang.js");
    std::fs::write(&hang, "globalThis.onmessage = () => { for (;;) {} };\n")
        .map_err(|e| format!("write hang entry: {e}"))?;
    let mut limits = WorkLimits::from_cfg(&WorkCfg::default(), None);
    limits.max_workers = 1;
    let mgr = WorkerManager::new(inmemory_make(), limits);
    let rt = probe_runtime();
    let r = rt.block_on(async {
        let id = mgr.spawn(&hang, None).map_err(|e| format!("spawn: {e}"))?;
        let payload = WorkPayload {
            json: serde_json::Value::Null,
            bytes: None,
        };
        let ticket = mgr
            .post(id, payload, Some(Duration::from_secs(15)))
            .map_err(|e| format!("post: {e}"))?;
        let mut max_tick = 0u64;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let t0 = Instant::now();
            tokio::time::sleep(Duration::from_millis(20)).await;
            let ms = t0.elapsed().as_millis() as u64;
            if ms > max_tick {
                max_tick = ms;
            }
        }
        // 收场：跨线程 terminate 忙者即时收敛（终审#4 同路径），ticket Drop =
        // mark_cancel（已完成槽位 no-op）。
        mgr.terminate(id);
        drop(ticket);
        Ok(max_tick)
    });
    mgr.shutdown_join();
    drop(rt);
    r
}

/// 六腿聚合（败腿名列表 / budget 腿实测 ms / 名额归零观测 / 主 loop max_tick_ms /
/// 败腿明细）。
type WorkerProbeLegs = (Vec<&'static str>, u64, usize, Option<u64>, Vec<String>);

/// ProbeFn：base 4 腿 + T6 两腿（spec §5.1 验收），共 6 腿。新腿是独立腿函数
/// （自管 manager/rt/临时目录），可被 probe_cmd_tests 直调。
fn probe_worker() -> ProbeOutcome {
    let r = off_runtime(|| -> Result<WorkerProbeLegs, String> {
        let (mut failed, budget_ms, live_after) = worker_base_legs()?;
        let mut details: Vec<String> = Vec::new();
        if let Err(e) = worker_oom_leg() {
            failed.push("oom");
            details.push(format!("oom: {e}"));
        }
        let max_tick_ms = match worker_latency_leg() {
            Ok(ms) if ms < 500 => Some(ms),
            Ok(ms) => {
                failed.push("latency");
                details.push(format!("latency: max_tick_ms={ms} (>=500)"));
                None
            }
            Err(e) => {
                failed.push("latency");
                details.push(format!("latency: {e}"));
                None
            }
        };
        Ok((failed, budget_ms, live_after, max_tick_ms, details))
    });
    let (failed, budget_ms, live_after, max_tick_ms, details) = match r {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return ProbeOutcome::fail(serde_json::json!({}), e),
        // off_runtime Err = 探针线程 panic（挂死护栏 assert 等）→ fail verdict。
        Err(e) => return ProbeOutcome::fail(serde_json::json!({}), e),
    };
    let legs_passed = 6 - failed.len();
    let metrics = serde_json::json!({
        "legs_passed": legs_passed,
        "budget_ms": budget_ms,
        "live_after": live_after,
        "max_tick_ms": max_tick_ms,
    });
    if failed.is_empty() {
        ProbeOutcome::pass(
            metrics,
            format!(
                "6/6 legs：roundtrip / budget(kind=budget) / overweight 拒 / 死后名额释放 / \
                 OOM 回收(kind=oom) / 主 loop 延迟(max_tick_ms={}<500)",
                max_tick_ms.unwrap_or(0)
            ),
        )
    } else {
        let mut d = format!("failed legs: {}", failed.join(", "));
        for e in &details {
            d.push_str("; ");
            d.push_str(e);
        }
        ProbeOutcome::fail(metrics, d)
    }
}

// ===== probe-budget：任务级看门狗预算 fail-fast =====

fn probe_budget() -> ProbeOutcome {
    let r = off_runtime(|| {
        let tmp = probe_dir("budget");
        let _g = TempDirGuard(tmp.clone());
        let task = tmp.join("tasks").join("task_hang.js");
        (|| -> Result<u64, String> {
            std::fs::create_dir_all(task.parent().expect("parent"))
                .map_err(|e| format!("mkdir tasks: {e}"))?;
            std::fs::write(
                &task,
                "export const budgetMs = 100;\nexport async function loop_body() { for (;;) {} }\n",
            )
            .map_err(|e| format!("write task: {e}"))?;
            // 1 worker / 池级 timeout 5s（被任务级预算覆盖）/ interval 100ms；
            // resume 闸直接放行（reload 交接语义不在探针范围）。
            let pool = TaskPool::new(
                1,
                Duration::from_secs(5),
                Duration::from_millis(100),
                loader_make(tmp.clone(), false),
                TaskRegistry::new(TaskEventLog::memory_only()),
                Arc::new(AtomicBool::new(true)),
            );
            pool.registry
                .upsert(TaskEntry::long("probe_budget_hang", task.clone()).with_budget(Some(100)));
            let t0 = Instant::now();
            pool.spawn();
            // deadline 有界轮询：注册表 Failed 且 last_error 含实际预算毫秒数（文案冻结）。
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut out = Err("budget did not trip the watchdog within 5s".to_string());
            loop {
                match pool
                    .registry
                    .get("probe_budget_hang")
                    .map(|e| (e.status, e.last_error.clone()))
                {
                    Some((TaskStatus::Failed, Some(err))) if err.contains("timeout (100ms)") => {
                        out = Ok(t0.elapsed().as_millis() as u64);
                        break;
                    }
                    Some((TaskStatus::Failed, other)) => {
                        out = Err(format!("task failed without budget timeout: {other:?}"));
                        break;
                    }
                    _ => {}
                }
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            pool.shutdown_and_join();
            out
        })()
    });
    match r {
        Ok(Ok(killed_within_ms)) => ProbeOutcome::pass(
            serde_json::json!({ "budget_ms": 100, "killed_within_ms": killed_within_ms }),
            "100ms 任务级预算杀掉死等 loop_body（注册表 Failed 含 timeout (100ms)）",
        ),
        Ok(Err(e)) => ProbeOutcome::fail(serde_json::json!({ "budget_ms": 100 }), e),
        Err(e) => ProbeOutcome::fail(serde_json::json!({}), e),
    }
}

// ===== probe-nodecompat：shim 承诺面验收（REQ-U3/U8，v0.1.150 P1a）=====

// 期望值独立预置（与实现无共享代码）：md5/sha1/sha256("abc") 官方向量、
// RFC 4231 case 1、RFC 7914 §11（c=1）、NIST SP 800-38A F.2.1、RC4 经典向量。
const NC_AES_KEY: &str = "2b7e151628aed2a6abf7158809cf4f3c";
const NC_AES_IV: &str = "000102030405060708090a0b0c0d0e0f";
const NC_AES_PT: &str = "6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e5130c81c46a35ce411e5fbc1191a0a52eff69f2445df4f9b17ad2b417be66c3710";
const NC_AES_CT: &str = "7649abac8119b246cee98e9b12e9197d5086cb9b507219ee95db113a917678b273bed6b8e3c1743b7116e69e222295163ff1caa1681fac09120eca307586e1a7";
const NC_RC4_KEY_HEX: &str = "4b6579"; // "Key"
const NC_RC4_PT_HEX: &str = "506c61696e74657874"; // "Plaintext"
const NC_RC4_CT: &str = "bbf316e8d940af0ad3";
const NC_THROW_COPY: &str = "node:zlib.gzipSync is not in oj's shim surface (see probe-nodecompat)";
const NC_THROW_COPY_CTOR: &str =
    "node:zlib.constructor is not in oj's shim surface (see probe-nodecompat)";

/// 裸跑执行一段 JS（loader Bridge，project_root = root；import 走真实
/// resolve/load 通道），取回 json.ok(data) 的 data。
fn run_probe_js(root: &std::path::Path, code: &str) -> Result<serde_json::Value, String> {
    let make = loader_make(root.to_path_buf(), false);
    let rt = probe_runtime();
    let r = rt.block_on(async {
        let b = make();
        let cap = b.run(code).await.map_err(|e| e.to_string())?;
        let v: serde_json::Value =
            serde_json::from_slice(&cap.body).map_err(|e| format!("envelope: {e}"))?;
        if v["code"] != 0 {
            return Err(format!("probe js: {}", v["msg"]));
        }
        Ok(v["data"].clone())
    });
    drop(rt);
    r
}

fn probe_nodecompat() -> ProbeOutcome {
    let r = off_runtime(nodecompat_leg);
    match r {
        Err(e) => ProbeOutcome::fail(serde_json::json!({}), e),
        Ok(Err(e)) => {
            ProbeOutcome::fail(serde_json::json!({ "surface_ok": 0, "vectors_ok": 0 }), e)
        }
        Ok(Ok((legs_passed, vectors_ok, failed))) => {
            let metrics =
                serde_json::json!({ "surface_ok": legs_passed, "vectors_ok": vectors_ok });
            if failed.is_empty() {
                ProbeOutcome::pass(
                    metrics,
                    "4/4 legs：承诺面 16 向量（crypto 10 + buffer 5 + zlib 1）/ 未承诺成员 \
                     throw 文案逐字 2 条 / 裸名回落 shim / node_modules 优先；Buffer 无 \
                     process 依赖由承诺面腿在无 process 全局的运行环境通过即证",
                )
            } else {
                ProbeOutcome::fail(metrics, format!("failed legs: {}", failed.join("; ")))
            }
        }
    }
}

/// 四腿：①承诺面逐项向量（crypto 6 成员 + buffer 基本面 + zlib 往返，期望值
/// Rust 侧独立预置）②未承诺成员 throw 文案逐字（gzipSync / proxy.constructor）
/// ③裸名 require('buffer') 回落 shim ④node_modules 命中优先。
/// 返回 (过腿数, 向量过数, 败腿明细)。无 skip 路径。
fn nodecompat_leg() -> Result<(usize, usize, Vec<String>), String> {
    let root = probe_dir("nodecompat");
    let _g = TempDirGuard(root.clone());
    // 腿 3 夹具：src/m/bare_buffer.js（CJS，require('buffer') 无 node_modules → 回落 shim）。
    let bare = root.join("src").join("m").join("bare_buffer.js");
    std::fs::create_dir_all(bare.parent().expect("parent")).map_err(|e| format!("mkdir: {e}"))?;
    std::fs::write(
        &bare,
        "const B = require('buffer');\nmodule.exports = { hex: B.from('abc').toString('hex') };\n",
    )
    .map_err(|e| format!("write bare_buffer: {e}"))?;
    let bare_spec = versioned_specifier(&bare).map_err(|e| format!("specifier: {e}"))?;
    let code = NC_PROBE_JS
        .replace("__AES_KEY__", NC_AES_KEY)
        .replace("__AES_IV__", NC_AES_IV)
        .replace("__AES_PT__", NC_AES_PT)
        .replace("__RC4_KEY__", NC_RC4_KEY_HEX)
        .replace("__RC4_PT__", NC_RC4_PT_HEX)
        .replace("__BARE_SPEC__", bare_spec.as_ref());
    let v = run_probe_js(&root, &code)?;

    // 腿 ①：承诺面向量（16 条，逐条命名便于 detail 定位败项）。
    let vectors: [(&str, bool); 16] = [
        ("crypto.md5", v["md5"] == "900150983cd24fb0d6963f7d28e17f72"),
        (
            "crypto.sha1",
            v["sha1"] == "a9993e364706816aba3e25717850c26c9cd0d89d",
        ),
        (
            "crypto.sha256",
            v["sha256"] == "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        ),
        (
            "crypto.hmac(rfc4231-case1)",
            v["hmac"] == "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
        ),
        (
            "crypto.pbkdf2Sync(rfc7914-c1)",
            v["pbkdf2"] == "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b",
        ),
        ("crypto.randomBytes(32)", v["rndLen"] == 32),
        // 加密侧含 PKCS#7 填充块：前 4 块逐字 NIST F.2.1 + 恰一个填充块。
        (
            "crypto.aesCt(nist-f21)",
            v["aesCt"]
                .as_str()
                .is_some_and(|s| s.len() == NC_AES_CT.len() + 32 && s.starts_with(NC_AES_CT)),
        ),
        ("crypto.aesDecrypt(nist-f21)", v["aesPt"] == NC_AES_PT),
        ("crypto.rc4(ct)", v["rc4"] == NC_RC4_CT),
        ("crypto.rc4(decrypt-back)", v["rc4Back"] == "Plaintext"),
        ("buffer.from-hex", v["bufHex"] == "616263"),
        ("buffer.writeReadUInt32LE", v["bufLE"] == 1),
        ("buffer.concat", v["bufConcatLen"] == 7),
        ("buffer.isBuffer", v["bufIsBuffer"] == true),
        ("buffer.byteLength", v["bufByteLength"] == 3),
        (
            "zlib.deflateInflateRaw",
            v["zlibBack"] == "hello world hello world",
        ),
    ];
    let mut failed: Vec<String> = Vec::new();
    let mut vectors_ok = 0usize;
    for (name, ok) in vectors {
        if ok {
            vectors_ok += 1;
        } else {
            failed.push(format!("surface:{name}"));
        }
    }
    let surface_ok = usize::from(failed.is_empty());

    // 腿 ②：未承诺成员 throw 文案逐字。
    let throws_ok = v["gzMsg"] == NC_THROW_COPY && v["ctorMsg"] == NC_THROW_COPY_CTOR;
    if !throws_ok {
        failed.push(format!(
            "throws: gzMsg={:?} ctorMsg={:?}",
            v["gzMsg"], v["ctorMsg"]
        ));
    }

    // 腿 ③：裸名回落 shim。
    let bare_ok = v["bareHex"] == "616263";
    if !bare_ok {
        failed.push(format!("bare: bareHex={:?}", v["bareHex"]));
    }

    // 腿 ④：node_modules 优先（独立 temp root，node_modules/buffer 命中包标志）。
    let pkg_root = probe_dir("nodecompat-pkg");
    let _pg = TempDirGuard(pkg_root.clone());
    for (rel, content) in [
        (
            "node_modules/buffer/package.json",
            r#"{"name":"buffer","main":"index.js"}"#,
        ),
        (
            "node_modules/buffer/index.js",
            "module.exports = { ojMarker: \"pkg\" };\n",
        ),
        (
            "src/m/pkg_buffer.js",
            "const B = require('buffer');\nmodule.exports = B.ojMarker;\n",
        ),
    ] {
        let p = pkg_root.join(rel);
        std::fs::create_dir_all(p.parent().expect("parent"))
            .map_err(|e| format!("mkdir {rel}: {e}"))?;
        std::fs::write(&p, content).map_err(|e| format!("write {rel}: {e}"))?;
    }
    let pkg_spec = versioned_specifier(&pkg_root.join("src").join("m").join("pkg_buffer.js"))
        .map_err(|e| format!("specifier: {e}"))?;
    let pkg_code = format!(
        "(async () => {{ try {{ const pkg = (await import(\"{pkg_spec}\")).default; \
         json.ok({{ marker: pkg }}); }} catch (e) {{ json.fail(1, String(e && e.message || e)); }} }})\
         ().catch((e) => json.fail(1, String(e && e.message || e)));"
    );
    let pkg_ok = matches!(run_probe_js(&pkg_root, &pkg_code)?, ref m if m["marker"] == "pkg");
    if !pkg_ok {
        failed.push("pkg: marker != \"pkg\"".to_string());
    }

    Ok((
        surface_ok + usize::from(throws_ok) + usize::from(bare_ok) + usize::from(pkg_ok),
        vectors_ok,
        failed,
    ))
}

/// 腿①②③探针体（占位符经 replace 填充——向量常量只在 Rust 侧预置，期望值
/// 不进 JS）：crypto 6 成员 + buffer 基本面 + zlib 往返 + throw 文案捕获 +
/// 裸名 require 回落。全 ASCII（ext 硬校验不涉，但保持仓库纪律）。
const NC_PROBE_JS: &str = r#"(async () => {
  const out = {};
  try {
    const nc = (await import("node:crypto")).default;
    const z = (await import("node:zlib")).default;
    const { Buffer } = await import("node:buffer");
    const hexOf = (u8) => Buffer.from(u8).toString("hex");
    const bytes = (hex) => Buffer.from(hex, "hex");
    out.md5 = nc.createHash("md5").update("abc").digest("hex");
    out.sha1 = nc.createHash("sha1").update("abc").digest("hex");
    out.sha256 = nc.createHash("sha256").update("abc").digest("hex");
    out.hmac = nc.createHmac("sha256", bytes("0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b")).update("Hi There").digest("hex");
    out.pbkdf2 = hexOf(nc.pbkdf2Sync("password", "salt", 1, 32, "sha256"));
    out.rndLen = nc.randomBytes(32).length;
    const key = bytes("__AES_KEY__");
    const iv = bytes("__AES_IV__");
    const e = nc.createCipheriv("aes-128-cbc", key, iv);
    out.aesCt = hexOf(Buffer.concat([e.update(bytes("__AES_PT__")), e.final()]));
    // NIST 官方向量是裸 CBC（无填充）；shim 两侧固定 PKCS#7，decrypt 侧吃本腿
    // 产出的含填充密文，期望值由 Rust 断言回裸 PT——两个方向各有独立预置期望。
    const d = nc.createDecipheriv("aes-128-cbc", key, iv);
    out.aesPt = hexOf(Buffer.concat([d.update(bytes(out.aesCt)), d.final()]));
    const rc = nc.createCipheriv("rc4", bytes("__RC4_KEY__"));
    out.rc4 = hexOf(Buffer.concat([rc.update(bytes("__RC4_PT__")), rc.final()]));
    const rd = nc.createDecipheriv("rc4", bytes("__RC4_KEY__"));
    out.rc4Back = Buffer.concat([rd.update(bytes(out.rc4)), rd.final()]).toString();
    out.bufHex = Buffer.from("abc").toString("hex");
    const a4 = Buffer.alloc(4);
    a4.writeUInt32LE(1);
    out.bufLE = a4.readUInt32LE(0);
    out.bufConcatLen = Buffer.concat([Buffer.from("abc"), a4]).length;
    out.bufIsBuffer = Buffer.isBuffer(a4) === true && Buffer.isBuffer({}) === false;
    out.bufByteLength = Buffer.byteLength("abc", "utf8");
    out.zlibBack = z.inflateRawSync(z.deflateRawSync("hello world hello world")).toString();
    let gz = null, ctor = null;
    try { z.gzipSync; } catch (err) { gz = err.message; }
    try { z.constructor; } catch (err) { ctor = err.message; }
    out.gzMsg = gz;
    out.ctorMsg = ctor;
    const bare = (await import("__BARE_SPEC__")).default;
    out.bareHex = bare.hex;
    json.ok(out);
  } catch (err) {
    json.fail(1, String(err && err.message || err));
  }
})().catch((e) => json.fail(1, String(e && e.message || e)));
"#;

// ===== probe-wasm：V8 内建 WebAssembly 装载/实例化/线性内存验收（REQ-U4，v0.1.151 P2）=====

/// 手工规范最小 wasm 模块：导出无参函数 `run` 返回 i32 42。逐段注释按 WebAssembly
/// 二进制规范（§Binary Format：LEB128 段 id + payload size 前缀）手工推导；
/// instantiate 通过即自证字节正确（探针唯一裁判）。
const WASM_RUN_42: [u8; 36] = [
    // preamble：magic "\0asm" + 二进制版本 1。
    0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00,
    // type 段（id=0x01，payload 5 字节）：vec 含 1 个 functype——0x60 形式，
    // 参数 vec 空（0x00），结果 vec 1 项（0x01）类型 i32（0x7f）。
    0x01, 0x05, 0x01, 0x60, 0x00, 0x01, 0x7f,
    // func 段（id=0x03，payload 2 字节）：vec 含 1 个函数索引 → 类型 [0]。
    0x03, 0x02, 0x01, 0x00,
    // export 段（id=0x07，payload 7 字节）：vec 含 1 条——name 长度 3（LEB）"run"
    // （72 75 6e），kind 0x00 = func，索引 0x00。
    0x07, 0x07, 0x01, 0x03, 0x72, 0x75, 0x6e, 0x00, 0x00,
    // code 段（id=0x0a，payload 6 字节）：vec 含 1 个函数体——body size 4（LEB），
    // 局部 vec 空（0x00），`i32.const 42`（0x41 0x2a，SLEB128），`end`（0x0b）。
    0x0a, 0x06, 0x01, 0x04, 0x00, 0x41, 0x2a, 0x0b,
];

/// 两腿探针体：字节常量点进 JS（占位符 replace，与 nodecompat 同型——期望值
/// 只在 Rust 侧预置）。全 ASCII。
const WASM_PROBE_JS: &str = r#"(async () => {
  const out = {};
  try {
    const { instance } = await WebAssembly.instantiate(new Uint8Array([__WASM_BYTES__]));
    out.run = instance.exports.run();
    const mem = new WebAssembly.Memory({ initial: 1 });
    out.growRet = mem.grow(1);
    out.memPages = mem.buffer.byteLength / 65536;
    json.ok(out);
  } catch (err) {
    json.fail(1, String(err && err.message || err));
  }
})().catch((e) => json.fail(1, String(e && e.message || e)));
"#;

/// 腿①：手工字节模块 instantiate → `exports.run() === 42`（装载 + 实例化 +
/// 执行三面一次覆盖）。腿②：`WebAssembly.Memory({initial:1}).grow(1)` →
/// `buffer.byteLength === 131072`（2 页 × 64KiB，线性内存面）。
/// 返回 (exports_ok, mem_pages, 败腿明细)。无 skip 路径。
fn wasm_leg() -> Result<(bool, u64, Vec<String>), String> {
    let root = probe_dir("wasm");
    let _g = TempDirGuard(root.clone());
    let code = WASM_PROBE_JS.replace(
        "__WASM_BYTES__",
        &WASM_RUN_42
            .iter()
            .map(u8::to_string)
            .collect::<Vec<_>>()
            .join(","),
    );
    let v = run_probe_js(&root, &code)?;
    let mut failed: Vec<String> = Vec::new();
    let exports_ok = v["run"] == 42;
    if !exports_ok {
        failed.push(format!("exports: run={:?} (expect 42)", v["run"]));
    }
    let mem_pages = v["memPages"].as_u64().unwrap_or(0);
    if mem_pages != 2 {
        failed.push(format!("memory: mem_pages={mem_pages} (expect 2)"));
    }
    Ok((exports_ok, mem_pages, failed))
}

fn probe_wasm() -> ProbeOutcome {
    let r = off_runtime(wasm_leg);
    match r {
        Err(e) => ProbeOutcome::fail(serde_json::json!({}), e),
        Ok(Err(e)) => ProbeOutcome::fail(
            serde_json::json!({
                "wasm_bytes": WASM_RUN_42.len(),
                "exports_ok": false,
                "mem_pages": 0,
            }),
            e,
        ),
        Ok(Ok((exports_ok, mem_pages, failed))) => {
            let metrics = serde_json::json!({
                "wasm_bytes": WASM_RUN_42.len(),
                "exports_ok": exports_ok,
                "mem_pages": mem_pages,
            });
            if failed.is_empty() {
                ProbeOutcome::pass(
                    metrics,
                    format!(
                        "2/2 legs：手工字节模块 instantiate → run()===42 / \
                         Memory(initial:1).grow(1) → buffer.byteLength={}（2 页×64KiB）",
                        mem_pages * 65536
                    ),
                )
            } else {
                ProbeOutcome::fail(metrics, format!("failed legs: {}", failed.join("; ")))
            }
        }
    }
}

// ===== probe-channel：blob chunk 通道 48MiB heapBudget 验收（REQ-U5，v0.1.151 P2）=====

/// 4MiB/块 × 12 笔 = 48MiB 验收代理；heapLimit 128MiB = < 2× 代理（决议冻结：
/// V8 峰值以「验收代理」度量——判据绑 fired 标志，非「跑完没崩」）。
/// 判据边界（终审负例实测）：guard 只盯 JS 堆——48MiB 全量攒单 Uint8Array
/// （backing store 驻留）再写出 fired=false 照样过；typed-array 载荷驻留不在判据内，
/// 同 §13 wasm 行。
const CHANNEL_CHUNK_BYTES: usize = 4 * 1024 * 1024;
const CHANNEL_CHUNKS: usize = 12;
const CHANNEL_TOTAL_BYTES: u64 = (CHANNEL_CHUNK_BYTES * CHANNEL_CHUNKS) as u64;
const CHANNEL_HEAP_LIMIT: usize = 128 * 1024 * 1024;

/// 探针体：helper writeChunks 48MiB（**async function\*** 产块——写侧逐笔过 op，
/// 任意时刻堆里只有一块在飞）→ readChunks for await 全量 → 滚动 FNV-1a。期望值
/// 不进 JS：srcSum 随块生成累计，Rust 侧只断 sum===srcSum + bytes/total 计数。
/// 全 ASCII（ext 模块硬校验）。
const CHANNEL_PROBE_JS: &str = r#"import { core } from "ext:core/mod.js";
const h = core.createLazyLoader("ext:bridge_ext/blob_chunks_impl.js")();
(async () => {
  const M = 1024 * 1024;
  const CHUNK = 4 * M;
  const fnv = (u8, s) => { let x = s >>> 0; for (let i = 0; i < u8.length; i++) { x ^= u8[i]; x = Math.imul(x, 16777619) >>> 0; } return x >>> 0; };
  const SEED = 2166136261;
  let srcSum = SEED;
  const gen = async function* () {
    for (let i = 0; i < 12; i++) {
      const c = new Uint8Array(CHUNK);
      for (let k = 0; k < CHUNK; k++) c[k] = (k * 31 + i + 1) & 0xff;
      srcSum = fnv(c, srcSum);
      yield c;
    }
  };
  const w = await h.writeChunks("ch/out.bin", gen());
  let sum = SEED, total = 0;
  for await (const blk of h.readChunks("ch/out.bin", { chunkBytes: CHUNK })) {
    sum = fnv(blk, sum);
    total += blk.length;
  }
  globalThis.__blobProbe = JSON.stringify({ bytes: w.bytes, total: total, srcSum: srcSum, sum: sum });
})().catch((e) => { globalThis.__blobProbe = JSON.stringify({ err: String(e && e.message || e) }); });
"#;

/// 腿：LocalBlob（temp dir）+ Extras.blobs 装配 Bridge（blob_tests 的
/// registry_with_default 同型）→ spawn_runtime 带 `Some(128MiB)`（heap_create_params
/// 与 near-heap-limit 回调两件套，runtime.rs 直用先例）→ lazy 通道跑探针体。
/// 返回 (bytes, total, sum_ok, heap_fired, 败腿明细)。无 skip 路径。
fn channel_leg() -> Result<(u64, u64, bool, bool, Vec<String>), String> {
    let rt0 = probe_runtime();
    rt0.block_on(channel_leg_run())
}

/// 异步体（blob_tests 的 run_blob_probe 同型：lazy 装载 + 事件循环排空在途 op，
/// 跑完后读 fired——terminated 路径上 OpState 标志照样可观测）。
async fn channel_leg_run() -> Result<(u64, u64, bool, bool, Vec<String>), String> {
    let root = probe_dir("channel");
    let _g = TempDirGuard(root.clone());
    let local = LocalBlob::new(&root, "/v1/api").map_err(|e| format!("local blob: {e}"))?;
    let b = Bridge::with_dbs_and_loader(
        HashMap::new(),
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
        None,
        Extras {
            blobs: Some(registry_with_default(Arc::new(local))),
            ..Default::default()
        },
    );
    let mut rt = spawn_runtime(&b.stable(), false, Some(CHANNEL_HEAP_LIMIT));
    let mut failed: Vec<String> = Vec::new();
    if let Err(e) = rt
        .lazy_load_es_module_with_code("ext:bridge_ext/blob_probe.js", CHANNEL_PROBE_JS.to_string())
    {
        let fired = heap_guard_fired(&rt);
        failed.push(format!("probe module: {e}"));
        return Ok((0, 0, false, fired, failed));
    }
    let loop_err = rt
        .run_event_loop(PollEventLoopOptions::default())
        .await
        .err()
        .map(|e| format!("event loop: {e}"));
    let global = rt
        .execute_script("channel_probe_read.js", "globalThis.__blobProbe")
        .map_err(|e| format!("probe result: {e}"))?;
    // scope 收在内层块：storage 随块析构放回 rt 借用，fired 判据在其后读。
    let s = {
        deno_core::scope!(scope, rt);
        deno_core::v8::Local::new(scope, global)
            .to_string(scope)
            .expect("__blobProbe must be a string")
            .to_rust_string_lossy(scope)
    };
    // fired 判据在跑完后读（先于 payload 解析，两条失败路径都带真实 fired）。
    let fired = heap_guard_fired(&rt);
    if let Some(e) = loop_err {
        failed.push(e);
        return Ok((0, 0, false, fired, failed));
    }
    let v: serde_json::Value =
        serde_json::from_str(&s).map_err(|e| format!("probe payload: {e}"))?;
    if let Some(err) = v["err"].as_str() {
        failed.push(format!("probe: {err}"));
        return Ok((0, 0, false, fired, failed));
    }
    let bytes = v["bytes"].as_u64().unwrap_or(0);
    let total = v["total"].as_u64().unwrap_or(0);
    let sum_ok = v["srcSum"].is_u64() && v["sum"] == v["srcSum"];
    Ok((bytes, total, sum_ok, fired, failed))
}

/// ProbeFn：单腿（写/读/校验/heap 四断言同腿聚合）。判据冻结：heap_fired==false
/// 是 pass 的必要条件——metrics 四键 bytes/chunk_bytes/heap_limit/heap_fired。
fn probe_channel() -> ProbeOutcome {
    let r = off_runtime(channel_leg);
    let (bytes, total, sum_ok, fired, mut failed) = match r {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            return ProbeOutcome::fail(
                serde_json::json!({
                    "bytes": 0,
                    "chunk_bytes": CHANNEL_CHUNK_BYTES,
                    "heap_limit": CHANNEL_HEAP_LIMIT,
                    "heap_fired": false,
                }),
                e,
            );
        }
        Err(e) => return ProbeOutcome::fail(serde_json::json!({}), e),
    };
    if bytes != CHANNEL_TOTAL_BYTES {
        failed.push(format!(
            "write: bytes={bytes} (expect {CHANNEL_TOTAL_BYTES})"
        ));
    }
    if total != CHANNEL_TOTAL_BYTES {
        failed.push(format!(
            "read: total={total} (expect {CHANNEL_TOTAL_BYTES})"
        ));
    }
    if !sum_ok {
        failed.push("checksum: sum != srcSum".to_string());
    }
    if fired {
        failed.push("heap: guard fired within 128MiB budget".to_string());
    }
    let metrics = serde_json::json!({
        "bytes": bytes,
        "chunk_bytes": CHANNEL_CHUNK_BYTES,
        "heap_limit": CHANNEL_HEAP_LIMIT,
        "heap_fired": fired,
    });
    if failed.is_empty() {
        ProbeOutcome::pass(
            metrics,
            format!(
                "48MiB 流式往返（{} 笔×4MiB，async function* 产块 / for await 排空）\
                 滚动 FNV-1a 相等；128MiB heap guard 未触发",
                CHANNEL_CHUNKS
            ),
        )
    } else {
        ProbeOutcome::fail(metrics, format!("failed legs: {}", failed.join("; ")))
    }
}

// ===== probe-cdp：CDP 全链路五腿 + 无 Chrome skip（REQ-U7，v0.1.153 P4；
// T3 注册 probe_defs——本任务交函数体 + skip 管道首次真用）=====

/// 含内联脚本的 data: URL 页面（脚本置 window.__marker=7）——setScriptExecutionDisabled
/// 的失效判定（真 Chrome 冒烟核实：disable 后 Runtime.evaluate 仍可用、页面脚本不执行，
/// 唯 marker 可观测）。纯文本 data: URL（无空格/无转义），免 base64 依赖。
#[cfg_attr(not(test), allow(dead_code))] // T3 注册 probe-cdp 后解除
fn cdp_marker_page() -> String {
    "data:text/html,<html><body><script>window.__marker=7</script><p>oj</p></body></html>"
        .to_string()
}

/// ProbeFn：无 Chrome（候选查找落空）→ skip（CI 门禁：exit 3 未豁免 / --allow-missing
/// cdp 后 0）；有 Chrome → 五腿 launch → navigate → evaluate(1+1)===2 → disable 失效
/// → re-enable 恢复 → printToPDF %PDF → close + shutdown_join。
#[cfg_attr(not(test), allow(dead_code))] // T3 注册 probe_defs 后解除
fn probe_cdp() -> ProbeOutcome {
    let cfg = ChromeCfg::default();
    let path = cfg.path.clone().or_else(find_chrome);
    cdp_leg(path, cfg)
}

/// 探针腿主体（path 可注入：None = 无 Chrome → skip verdict，单测不经 env 钉死）。
#[cfg_attr(not(test), allow(dead_code))] // T3 注册 probe_defs 后解除
fn cdp_leg(path: Option<String>, mut cfg: ChromeCfg) -> ProbeOutcome {
    let Some(path) = path else {
        return ProbeOutcome::skip(
            serde_json::json!({}),
            "no Chrome/Chromium found — set CHROME_PATH (or chrome.path); probe skipped \
             (CI gate: exit 3 unless --allow-missing cdp)",
        );
    };
    cfg.path = Some(path);
    let transport = if cfg.port_mode_effective() {
        "port"
    } else {
        "pipe"
    };
    let r = off_runtime_deadline(60, move || cdp_legs(cfg));
    let (pdf_bytes, failed) = match r {
        Err(e) => (0, vec![e]),
        Ok(Err(e)) => (0, vec![e]),
        Ok(Ok((pdf_bytes, failed))) => (pdf_bytes, failed),
    };
    let metrics = serde_json::json!({
        "transport": transport,
        "pdf_bytes": pdf_bytes,
        "targets_leaked": usize::from(!failed.is_empty()),
    });
    if failed.is_empty() {
        ProbeOutcome::pass(
            metrics,
            "5/5 legs：launch → navigate(data: URL) → evaluate(1+1)===2 → \
             setScriptExecutionDisabled(true) 后页面脚本失效（marker undefined）→ \
             re-enable 恢复（marker 7）→ printToPDF %PDF → close + shutdown_join",
        )
    } else {
        ProbeOutcome::fail(metrics, format!("failed legs: {}", failed.join("; ")))
    }
}

/// 五腿聚合（marker_page 腿内三过导航共享一个 Chrome 实例）。返回 (pdf 字节数, 败腿)。
#[cfg_attr(not(test), allow(dead_code))] // T3 注册 probe_defs 后解除
fn cdp_legs(cfg: ChromeCfg) -> Result<(u64, Vec<String>), String> {
    let root = probe_dir("cdp");
    let _g = TempDirGuard(root.clone());
    let mgr = ChromeManager::new(cfg, root);
    let mut failed: Vec<String> = Vec::new();
    let id = mgr
        .launch()
        .map_err(|e| format!("launch: {e}"))
        .inspect_err(|_| {
            mgr.shutdown_join();
        })?;
    let mut pdf_bytes = 0u64;
    let mut leg = |name: &'static str, r: Result<(), String>| {
        if let Err(e) = r {
            failed.push(format!("{name}: {e}"));
        }
    };
    // 腿 1+2：launch（上面）+ navigate（data: URL，内联脚本置 marker）。
    leg(
        "navigate",
        mgr.navigate(id, &cdp_marker_page())
            .map_err(|e| e.to_string()),
    );
    // 腿 3：evaluate("1+1") === 2。
    leg(
        "evaluate",
        (|| -> Result<(), String> {
            let out = mgr
                .evaluate(id, "1+1", Duration::from_secs(5))
                .map_err(|e| e.to_string())?;
            if out.value != 2 {
                return Err(format!("1+1 != 2: {}", out.value));
            }
            Ok(())
        })(),
    );
    // 腿 4：disable → 页面脚本失效（marker undefined）。
    leg(
        "script_disabled",
        (|| -> Result<(), String> {
            mgr.set_script_execution_disabled(id, true)
                .map_err(|e| e.to_string())?;
            mgr.navigate(id, &cdp_marker_page())
                .map_err(|e| e.to_string())?;
            let out = mgr
                .evaluate(id, "window.__marker", Duration::from_secs(5))
                .map_err(|e| e.to_string())?;
            if out.value != serde_json::Value::Null {
                return Err(format!("marker 应 undefined（脚本未失效）: {}", out.value));
            }
            mgr.set_script_execution_disabled(id, false)
                .map_err(|e| e.to_string())?;
            mgr.navigate(id, &cdp_marker_page())
                .map_err(|e| e.to_string())?;
            let out = mgr
                .evaluate(id, "window.__marker", Duration::from_secs(5))
                .map_err(|e| e.to_string())?;
            if out.value != 7 {
                return Err(format!("re-enable 后 marker 应为 7: {}", out.value));
            }
            Ok(())
        })(),
    );
    // 腿 5：printToPDF 非空 %PDF 头。
    leg(
        "print_to_pdf",
        (|| -> Result<(), String> {
            let pdf = mgr
                .print_to_pdf(id, serde_json::json!({}))
                .map_err(|e| e.to_string())?;
            if !pdf.starts_with(b"%PDF") {
                return Err(format!("pdf header: {:?}", &pdf[..pdf.len().min(4)]));
            }
            pdf_bytes = pdf.len() as u64;
            Ok(())
        })(),
    );
    // 收场：close + shutdown_join（不挂死；失败记入败腿）。
    leg("close", mgr.close_target(id).map_err(|e| e.to_string()));
    mgr.shutdown_join();
    Ok((pdf_bytes, failed))
}

#[cfg(test)]
#[path = "probe_cmd_tests.rs"]
mod tests;
