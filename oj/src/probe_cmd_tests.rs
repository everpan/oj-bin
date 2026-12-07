use super::*;

// ===== CI 契约（退出码 0/1/3 + json schema 键冻结）：假 ProbeFn 表 =====

fn out_pass() -> ProbeOutcome {
    ProbeOutcome {
        verdict: Verdict::Pass,
        metrics: serde_json::json!({ "n": 1 }),
        detail: "ok".into(),
    }
}

fn out_fail() -> ProbeOutcome {
    ProbeOutcome {
        verdict: Verdict::Fail,
        metrics: serde_json::json!({}),
        detail: "boom".into(),
    }
}

fn out_skip() -> ProbeOutcome {
    ProbeOutcome {
        verdict: Verdict::Skip,
        metrics: serde_json::json!({}),
        detail: "backend unavailable".into(),
    }
}

fn t_pass() -> ProbeOutcome {
    out_pass()
}

fn t_fail() -> ProbeOutcome {
    out_fail()
}

fn t_skip() -> ProbeOutcome {
    out_skip()
}

/// 必然 panic 的假探针（走真探针同款 off_runtime 隔离）：panic → fail verdict，
/// runner 走完不外抛。
fn t_panic() -> ProbeOutcome {
    let o = off_runtime(|| panic!("boom-in-probe"));
    match o {
        Err(e) => ProbeOutcome::fail(serde_json::json!({}), e),
        Ok(()) => ProbeOutcome::pass(serde_json::json!({}), "unreachable"),
    }
}

/// 退出码总映射（契约逐字）：全 pass → 0；任一 fail → 1；skip 未豁免 → 3；
/// skip 被 allow-missing 豁免 → 0。
#[test]
fn exit_code_mapping() {
    let defs = [("a", t_pass as ProbeFn), ("b", t_fail), ("c", t_skip)];
    assert_eq!(run_defs(&defs, &["a".to_string()], &[], "json").0, 0);
    assert_eq!(run_defs(&defs, &["b".to_string()], &[], "json").0, 1);
    assert_eq!(run_defs(&defs, &["c".to_string()], &[], "json").0, 3);
    assert_eq!(
        run_defs(&defs, &["c".to_string()], &["c".to_string()], "json").0,
        0
    );
}

/// 探针线程 panic（含腿内 deadline assert）→ fail verdict + detail 带 panic 摘要，
/// runner 走完后续探针，退码落在契约内（1）。
#[test]
fn probe_panic_maps_to_fail_verdict() {
    let defs = [("a", t_panic as ProbeFn), ("b", t_pass)];
    let (code, out) = run_defs(&defs, &[], &[], "json");
    assert_eq!(code, 1);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["results"][0]["verdict"], "fail");
    let detail = v["results"][0]["detail"].as_str().unwrap();
    assert!(!detail.is_empty());
    assert!(detail.contains("boom-in-probe"), "{detail}");
    assert_eq!(v["results"][1]["verdict"], "pass", "runner 应走完后续探针");
    assert_eq!(v["summary"]["fail"], 1);
    assert_eq!(v["summary"]["pass"], 1);
}

/// 退出码映射：全 pass → 0。
#[test]
fn exit_code_all_pass_zero() {
    let defs = [("a", t_pass as ProbeFn), ("b", t_pass)];
    assert_eq!(run_defs(&defs, &[], &[], "json").0, 0);
}

/// 退出码映射：任一 fail → 1（压过其他任何 verdict）。
#[test]
fn exit_code_any_fail_one() {
    let defs = [("a", t_pass as ProbeFn), ("b", t_fail), ("c", t_skip)];
    assert_eq!(run_defs(&defs, &[], &[], "json").0, 1);
    // 具名子集命中 fail 同样 1。
    assert_eq!(run_defs(&defs, &["b".to_string()], &[], "json").0, 1);
}

/// 退出码映射：skip 且未被 --allow-missing 豁免 → 3（clap 参数错误占 2，错开）。
#[test]
fn exit_code_skip_unexempted_three() {
    let defs = [("a", t_pass as ProbeFn), ("b", t_skip)];
    assert_eq!(run_defs(&defs, &[], &[], "json").0, 3);
}

/// 退出码映射：skip 被 allow-missing 豁免 → 0（结果仍如实报 skip）。
#[test]
fn exit_code_skip_exempted_zero() {
    let defs = [("a", t_pass as ProbeFn), ("b", t_skip)];
    let (code, out) = run_defs(&defs, &[], &["b".to_string()], "json");
    assert_eq!(code, 0);
    assert!(out.contains("skip"), "豁免的 skip 仍应在结果里如实呈现");
}

/// json 输出 schema 键冻结：顶层 results/summary、results[] 四键、summary 三键；
/// stdout 严格单行。
#[test]
fn json_schema_keys_frozen() {
    let defs = [("a", t_pass as ProbeFn), ("b", t_fail)];
    let (code, out) = run_defs(&defs, &[], &[], "json");
    assert_eq!(code, 1);
    assert!(!out.contains('\n'), "json 必须单行: {out:?}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let mut top: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    top.sort_unstable();
    assert_eq!(top, ["results", "summary"]);
    let r0 = &v["results"][0];
    let mut keys: Vec<&str> = r0.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["detail", "metrics", "probe", "verdict"]);
    assert_eq!(r0["probe"], "a");
    assert_eq!(r0["verdict"], "pass");
    assert!(r0["metrics"].is_object());
    assert_eq!(r0["detail"], "ok");
    assert_eq!(v["results"][1]["probe"], "b");
    assert_eq!(v["results"][1]["verdict"], "fail");
    let mut s: Vec<&str> = v["summary"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    s.sort_unstable();
    assert_eq!(s, ["fail", "pass", "skip"]);
    assert_eq!(v["summary"]["pass"], 1);
    assert_eq!(v["summary"]["fail"], 1);
    assert_eq!(v["summary"]["skip"], 0);
}

/// 未知 probe 名 → Err（main 层映射 exit 2，clap 参数错误语义）。
#[test]
fn unknown_probe_name_errors() {
    let defs = probe_defs();
    assert!(
        validate_requested(&defs, &["worker".to_string(), "nope".to_string()]).is_err(),
        "未注册名必须 Err"
    );
    let e = validate_requested(&defs, &["nope".to_string()]).unwrap_err();
    assert!(e.contains("nope"), "{e}");
    // 空请求 = 全量，合法；已注册名逐一合法。
    assert!(validate_requested(&defs, &[]).is_ok());
    for (name, _) in &defs {
        assert!(validate_requested(&defs, &[name.to_string()]).is_ok());
    }
}

// ===== 真探针（裸跑行为测试；腿内有 deadline 有界轮询，不挂死）=====

/// probe-bundle：temp 目录合成 3MB 单文件 ESM，import 断言 boom()===42。
#[test]
fn probe_bundle_import_passes() {
    let o = probe_bundle();
    assert_eq!(o.verdict, Verdict::Pass, "detail={}", o.detail);
    assert!(o.metrics["bytes"].as_u64().unwrap() >= 3 * 1024 * 1024);
    assert!(o.metrics["cold_load_ms"].as_u64().is_some());
}

/// probe-worker 原 4 腿（roundtrip / budget(kind=budget) / overweight 拒 / 死后
/// 名额释放）：直调 worker_base_legs——不串 T6 新腿（两腿各自独立直调，见下），
/// 本用例保持秒级（否则整探针测试被迫 10s+）。
#[test]
fn probe_worker_legs_pass() {
    match worker_base_legs() {
        Ok((failed, budget_ms, live_after)) => {
            assert!(failed.is_empty(), "failed legs: {failed:?}");
            assert!(budget_ms > 0, "budget 腿应实测耗时: {budget_ms}");
            assert_eq!(live_after, 0, "死后名额应归零");
        }
        Err(e) => panic!("worker base legs: {e}"),
    }
}

/// T6 OOM 回收腿直调（spec §5.1 冻结验收）：64MiB heap worker 投递深爬升 →
/// 工单落 Err(kind=oom) → 名额释放 → 同 manager 可再 spawn；主进程存活 =
/// 本用例返回本身（任何 panic 即 fail）。
#[test]
fn probe_worker_oom_leg() {
    worker_oom_leg().unwrap_or_else(|e| panic!("oom leg: {e}"));
}

/// T6 主 loop 延迟腿直调（spec §5.1 冻结验收）：10s 紧死循环 worker 期间，
/// 探针自身 runtime 的 20ms tick 最大延迟 < 500ms。
#[test]
fn probe_worker_main_loop_latency_leg() {
    let ms = worker_latency_leg().unwrap_or_else(|e| panic!("latency leg: {e}"));
    assert!(ms < 500, "max_tick_ms should stay < 500, got {ms}");
}

/// probe-budget：100ms 任务级预算杀掉死等 loop_body，注册表 Failed 含 timeout (100ms)。
#[test]
fn probe_budget_fails_fast_leg_passes() {
    let o = probe_budget();
    assert_eq!(o.verdict, Verdict::Pass, "detail={}", o.detail);
    assert_eq!(o.metrics["budget_ms"], 100);
    assert!(o.metrics["killed_within_ms"].as_u64().is_some());
}

/// probe-nodecompat（REQ-U3/U8）：shim 承诺面验收四腿全过 ——
/// 承诺面向量（crypto/buffer/zlib）、未承诺成员 throw 文案逐字、裸名回落 shim、
/// node_modules 优先；metrics 冻结两键 surface_ok=4 / vectors_ok=16。
#[test]
fn probe_nodecompat_legs_pass() {
    let o = probe_nodecompat();
    assert_eq!(o.verdict, Verdict::Pass, "detail={}", o.detail);
    assert_eq!(o.metrics["surface_ok"], 4);
    assert_eq!(o.metrics["vectors_ok"], 16);
}

/// probe-wasm（REQ-U4，v0.1.151 P2）：WebAssembly 是 V8 内建——手工字节模块
/// instantiate → run()===42 + Memory(initial:1).grow(1) 线性内存 2 页。
/// metrics 冻结三键 wasm_bytes/exports_ok/mem_pages。
#[test]
fn probe_wasm_legs_pass() {
    let o = probe_wasm();
    assert_eq!(o.verdict, Verdict::Pass, "detail={}", o.detail);
    assert_eq!(o.metrics["wasm_bytes"], 36);
    assert_eq!(o.metrics["exports_ok"], true);
    assert_eq!(o.metrics["mem_pages"], 2);
}

/// probe-channel（REQ-U5，v0.1.151 P2）：48MiB 流式往返（12 笔×4MiB，async
/// function* 产块）在 128MiB heap 限额内完成。判据绑 fired 标志（冻结）：metrics
/// 四键 bytes/chunk_bytes/heap_limit/heap_fired，heap_fired==false 即 pass——
/// 非「跑完没崩」（无 heapLimit 的跑通是永真）。
#[test]
fn probe_channel_roundtrip_within_heap_budget() {
    let o = probe_channel();
    assert_eq!(o.verdict, Verdict::Pass, "detail={}", o.detail);
    assert_eq!(o.metrics["bytes"], 48 * 1024 * 1024);
    assert_eq!(o.metrics["chunk_bytes"], 4 * 1024 * 1024);
    assert_eq!(o.metrics["heap_limit"], 128 * 1024 * 1024);
    assert_eq!(o.metrics["heap_fired"], false);
}

/// probe_defs 注册：七探针（cdp 第七位，顺序即呈现顺序）。
#[test]
fn probe_defs_registry_seven_probes() {
    let names: Vec<&str> = probe_defs().iter().map(|(n, _)| *n).collect();
    assert_eq!(
        names,
        [
            "bundle",
            "worker",
            "budget",
            "nodecompat",
            "wasm",
            "channel",
            "cdp"
        ]
    );
}

// ===== probe-cdp（v0.1.153 P4 T3：已注册 probe_defs 第七位；skip 管道首次真用）=====

/// 无解析路径（None）→ skip verdict + detail 说明 CHROME_PATH/chrome.path（skip
/// 管道契约：不占 pass/fail，退出码 3 或 --allow-missing 豁免后 0——由 runner 层
/// 既有用例覆盖）。不经 env，全机确定性。
#[test]
fn probe_cdp_skips_without_resolved_path() {
    let o = cdp_leg(None, ChromeCfg::default());
    assert_eq!(o.verdict, Verdict::Skip, "detail={}", o.detail);
    assert!(o.detail.contains("CHROME_PATH"), "detail={}", o.detail);
    assert_eq!(o.metrics, serde_json::json!({}), "skip 无量测值");
}

/// 有 Chrome 的机器上（本仓 CI 之外的本机）probe-cdp 全过 + metrics 三键；无 Chrome
/// 的机器上 verdict 必为 skip（skip 管道真值——任何环境都不 fail）。真 Chrome 五腿
/// 不进默认测试面（评审 R1 门控纪律）：`#[ignore]` + `OJ_TEST_CHROME=1` 门。
#[test]
#[ignore = "真 Chrome 探针腿：OJ_TEST_CHROME=1 时 cargo test --release -p oj --lib -- --ignored"]
fn probe_cdp_verdict_never_fail() {
    if std::env::var("OJ_TEST_CHROME")
        .ok()
        .filter(|s| s == "1")
        .is_none()
    {
        eprintln!("skip: OJ_TEST_CHROME=1 未设（CI 无 Chrome 不红）");
        return;
    }
    // 走真门面（probe_cdp → 解析路径 → skip 或五腿），不复制解析逻辑。
    let o = probe_cdp();
    if find_chrome().is_none() {
        assert_eq!(
            o.verdict,
            Verdict::Skip,
            "无 Chrome 环境必须 skip: {}",
            o.detail
        );
    } else {
        assert_eq!(o.verdict, Verdict::Pass, "detail={}", o.detail);
        assert_eq!(o.metrics["legs_failed"], 0);
        assert!(
            o.metrics["pdf_bytes"].as_u64().unwrap_or(0) > 4,
            "pdf_bytes={:?}",
            o.metrics["pdf_bytes"]
        );
    }
}

/// cdp 已注册（第七位）：--probes cdp 请求合法（validate_requested 不再报未知名）。
#[test]
fn probe_defs_registry_cdp_registered_and_requestable() {
    let defs = probe_defs();
    assert!(defs.iter().any(|(n, _)| *n == "cdp"));
    assert_eq!(
        validate_requested(&defs, &["cdp".to_string()]),
        Ok(()),
        "cdp 应为已注册名"
    );
}
