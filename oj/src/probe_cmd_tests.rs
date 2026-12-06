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

/// probe-worker：roundtrip / budget(kind=budget) / overweight 拒 / 死后名额释放 四腿。
#[test]
fn probe_worker_legs_pass() {
    let o = probe_worker();
    assert_eq!(o.verdict, Verdict::Pass, "detail={}", o.detail);
    assert_eq!(o.metrics["legs_passed"], 4);
    assert_eq!(o.metrics["live_after"], 0);
}

/// probe-budget：100ms 任务级预算杀掉死等 loop_body，注册表 Failed 含 timeout (100ms)。
#[test]
fn probe_budget_fails_fast_leg_passes() {
    let o = probe_budget();
    assert_eq!(o.verdict, Verdict::Pass, "detail={}", o.detail);
    assert_eq!(o.metrics["budget_ms"], 100);
    assert!(o.metrics["killed_within_ms"].as_u64().is_some());
}
