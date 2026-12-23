use super::*;

// ===== 帧层单元（无 Chrome 也跑；pipe 帧语义经真 Chrome 冒烟核实：逐条 JSON 文本 +
// NUL 分隔，无长度前缀——见 task-1-report.md 实测结论）=====

/// 完整输入：一条消息 + NUL → 原样解析。
#[test]
fn frame_complete_single_message() {
    let mut fb = FrameBuffer::new(1024);
    assert_eq!(fb.next_message().unwrap(), None, "空缓冲 = 还不够一条");
    fb.feed(br#"{"id":1,"result":{"ok":true}}"#);
    assert_eq!(fb.next_message().unwrap(), None, "无 NUL 分隔 = 消息未完");
    fb.feed(b"\0");
    let msg = fb.next_message().unwrap().expect("完整消息");
    assert_eq!(msg["id"], 1);
    assert_eq!(msg["result"]["ok"], true);
    assert_eq!(fb.next_message().unwrap(), None, "缓冲应已排空");
}

/// 截断输入：半条消息先到，补齐后应产出同一条。
#[test]
fn frame_truncated_then_completed() {
    let mut fb = FrameBuffer::new(1024);
    fb.feed(br#"{"id":7,"method":"Target.createT"#);
    assert_eq!(fb.next_message().unwrap(), None);
    fb.feed(br#"arget","params":{"url":"about:blank"}}"#);
    assert_eq!(fb.next_message().unwrap(), None, "补齐文本仍无 NUL");
    fb.feed(b"\0");
    let msg = fb.next_message().unwrap().expect("拼接后完整");
    assert_eq!(msg["method"], "Target.createTarget");
}

/// 拼接输入：两条（或更多）消息连着到达 → 按序逐条产出。
#[test]
fn frame_concatenated_two_messages() {
    let mut fb = FrameBuffer::new(1024);
    fb.feed(br#"{"id":1,"result":{}}"#);
    fb.feed(&[0]);
    fb.feed(br#"{"id":2,"result":{"v":42}}"#);
    fb.feed(&[0]);
    assert_eq!(fb.next_message().unwrap().expect("第一条")["id"], 1);
    assert_eq!(fb.next_message().unwrap().expect("第二条")["id"], 2);
    assert_eq!(fb.next_message().unwrap(), None);
}

/// 消息体内含转义引号与花括号的 JSON（NUL 分隔不受字符串内容干扰）。
#[test]
fn frame_json_escapes_and_braces_inside_strings() {
    let mut fb = FrameBuffer::new(1024);
    fb.feed(br#"{"id":3,"result":{"value":"a\"b}{}{"}}"#);
    fb.feed(&[0]);
    let msg = fb.next_message().unwrap().expect("转义内容不破坏分帧");
    assert_eq!(msg["result"]["value"], "a\"b}{}{");
}

/// 损坏流：NUL 段不是合法 JSON → Transport 级错误（不可自愈）。
#[test]
fn frame_corrupt_segment_is_transport_error() {
    let mut fb = FrameBuffer::new(1024);
    fb.feed(b"not-json-at-all");
    fb.feed(&[0]);
    assert!(fb.next_message().is_err(), "损坏段应报错");
}

/// 在途上限：无 NUL 的超限字节流 → 上限错误（防单条消息吃满内存）。
#[test]
fn frame_inflight_cap_over_limit_errors() {
    let mut fb = FrameBuffer::new(64);
    fb.feed(&[b'a'; 100]);
    assert!(fb.next_message().is_err(), "超限应报错");
}

// ===== JSON-RPC id 匹配与 pending 表（FfiGuard 取消语义）=====

/// 响应按 id 命中 pending；事件（无 id）与未知 id 均不得误伤既有 pending。
#[test]
fn jsonrpc_id_match_resolves_pending() {
    let slab = PendingSlab::new();
    slab.insert(1, 10);
    slab.insert(2, 10);
    // id=1 的响应
    assert!(route_message(
        &slab,
        &serde_json::json!({"id": 1, "result": {"v": 2}})
    ));
    let got = slab.take(1).expect("id=1 应已可取");
    assert_eq!(got.unwrap()["v"], 2);
    assert_eq!(slab.len(), 1, "只剩 id=2");
    // 无 id 事件：不路由、不影响 pending
    assert!(!route_message(
        &slab,
        &serde_json::json!({"method": "Page.loadEventFired"})
    ));
    assert_eq!(slab.len(), 1);
    // 未知 id：忽略（不 panic、不误清）
    assert!(route_message(
        &slab,
        &serde_json::json!({"id": 999, "result": {}})
    ));
    assert_eq!(slab.len(), 1, "未知 id 不得清掉 id=2");
}

/// awaiter drop → mark_cancel 即时移除 + 墓碑入队；pump 事后写结果 = 查墓碑丢弃，
/// 槽位无滞留无泄漏。
#[test]
fn pending_cancel_marks_and_no_leak() {
    let slab = Arc::new(PendingSlab::new());
    // 正常路径先验证：resolve 后 take 拿走，表清空
    slab.insert(1, 10);
    slab.resolve(1, Ok(serde_json::json!({"ok": 1})));
    assert!(slab.take(1).is_some());
    assert_eq!(slab.len(), 0);
    // 取消路径：guard drop = mark_cancel（即时移除 + 墓碑）
    slab.insert(2, 10);
    {
        let _g = PendingGuard::new(&slab, 2);
    }
    assert!(
        slab.tombstones_snapshot().contains(&2),
        "取消应记入墓碑 FIFO"
    );
    slab.resolve(2, Ok(serde_json::json!({"late": 1})));
    assert_eq!(
        slab.len(),
        0,
        "取消后迟到结果必须被丢弃并回收槽位（无泄漏）"
    );
    assert!(slab.take(2).is_none(), "取消槽位不可再取");
    // 单实例死亡只清自己的 pending（并发实例不互踩）
    slab.insert(10, 100);
    slab.insert(11, 200);
    slab.resolve_instance(100, ChromeError::TargetClosed);
    assert_eq!(slab.take(10), Some(Err(ChromeError::TargetClosed)));
    assert_eq!(slab.len(), 1, "实例 200 的 pending 应不受牵连");
    slab.resolve(11, Ok(serde_json::json!({"v": 1})));
    assert!(slab.take(11).is_some());
    assert_eq!(slab.len(), 0);
    // 取消且响应永不到来的兜底：pump Die 终局清场（drain 全表）
    let entry3 = slab.insert(3, 10);
    slab.resolve_all();
    assert_eq!(slab.len(), 0, "Die 应清空整张表");
    assert_eq!(slab.take(3), None, "终局清场后无槽位可取");
    let _ = entry3;
}

/// 体积闸文案冻结：`chrome: payload exceeds <n>MiB limit`（n = 闸值 MiB 数）。
#[test]
fn payload_over_limit_display_frozen() {
    let e = ChromeError::PayloadOverLimit {
        got: 11 * 1024 * 1024,
        limit: 10 * 1024 * 1024,
    };
    assert_eq!(e.to_string(), "chrome: payload exceeds 10MiB limit");
    let e = ChromeError::PayloadOverLimit {
        got: 257 * 1024 * 1024,
        limit: 256 * 1024 * 1024,
    };
    assert_eq!(e.to_string(), "chrome: payload exceeds 256MiB limit");
    assert_eq!(
        ChromeError::NoChrome.to_string(),
        "chrome: no Chrome/Chromium found (set chrome.path or CHROME_PATH)"
    );
}

/// env / 候选覆写表串行守卫：find_chrome 读 CHROME_PATH env 与（cfg(test)）候选
/// 覆写表，均为进程全局——并发用例（env 用例 / JS 通道腿 / 真腿 gate）互踩即 flake，
/// 统一进本锁（每用例恰取一次，chrome_gate 不内取防重入死锁）。
pub(crate) static ENV_LOCK: Mutex<()> = Mutex::new(());

/// 系统候选查找：CHROME_PATH env 优先且必须存在；不存在则回落候选表。
#[test]
fn find_chrome_env_path_honored() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let file = std::env::temp_dir().join(format!("oj-cdp-fake-chrome-{}", std::process::id()));
    std::fs::write(&file, b"#!/bin/sh\n").expect("write fake chrome");
    // edition 2024：set_var/remove_var unsafe（secret.rs 同款注记；本用例独占 CHROME_PATH，
    // 其余 cdp 测试不读 env）。
    unsafe {
        std::env::set_var("CHROME_PATH", &file);
    }
    assert_eq!(find_chrome(), Some(file.display().to_string()));
    // 不存在的 env 路径：回落候选表（本机/CI 均合法——只断不取 env 值本身）。
    unsafe {
        std::env::set_var("CHROME_PATH", "/nonexistent/oj-no-chrome-here");
    }
    let fallen = find_chrome();
    assert_ne!(fallen.as_deref(), Some("/nonexistent/oj-no-chrome-here"));
    unsafe {
        std::env::remove_var("CHROME_PATH");
    }
    let _ = std::fs::remove_file(&file);
}

// ===== 真 Chrome 集成腿（#[ignore] 默认；OJ_TEST_CHROME=1 开启。CI 无 Chrome 不红；
// probe-cdp 即「无 Chrome → skip」的门面）=====

/// 有 Chrome 才跑的公共开门（env 未设 → eprintln skip 并返回 None）。
fn chrome_gate() -> bool {
    if std::env::var("OJ_TEST_CHROME")
        .ok()
        .filter(|s| s == "1")
        .is_none()
    {
        eprintln!("skip: OJ_TEST_CHROME=1 未设（CI 无 Chrome 不红）");
        return false;
    }
    if find_chrome().is_none() {
        eprintln!("skip: 系统无 Chrome（CHROME_PATH 亦未命中）");
        return false;
    }
    true
}

fn temp_root(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("oj-cdp-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("mkdir cdp test root");
    d
}

/// 含内联脚本的 data: URL 页面（脚本置 window.__marker=7）——setScriptExecutionDisabled
/// 的失效判定用（真 Chrome 冒烟核实：disable 后 Runtime.evaluate 仍可用，但页面脚本
/// 不执行 → __marker undefined；详见 task-1-report.md 实测结论）。
fn marker_page() -> String {
    let html = b"<html><body><script>window.__marker = 7</script><p>oj</p></body></html>";
    format!(
        "data:text/html;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(html)
    )
}

/// 五腿：launch → navigate → evaluate(1+1)==2 → disable 失效 → re-enable 恢复 →
/// printToPDF %PDF → close → shutdown_join 不挂死。
#[test]
#[ignore = "真 Chrome 集成腿：OJ_TEST_CHROME=1 时 cargo test --release -- --ignored"]
fn chrome_real_legs_launch_navigate_evaluate_pdf_close() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !chrome_gate() {
        return;
    }
    let root = temp_root("legs");
    let mgr = ChromeManager::new(ChromeCfg::default(), root.clone());
    let id = mgr.launch().expect("launch chrome");
    let t0 = std::time::Instant::now();

    mgr.navigate(id, &marker_page()).expect("navigate");
    let out = mgr
        .evaluate(id, "1+1", std::time::Duration::from_secs(5))
        .expect("evaluate 1+1");
    assert_eq!(out.exception, None, "1+1 不应有异常");
    assert_eq!(out.value, 2);

    // disable → 页面脚本失效（marker undefined）
    mgr.set_script_execution_disabled(id, true)
        .expect("disable");
    mgr.navigate(id, &marker_page())
        .expect("navigate (disabled)");
    let out = mgr
        .evaluate(id, "window.__marker", std::time::Duration::from_secs(5))
        .expect("evaluate marker (disabled)");
    assert_eq!(
        out.value,
        serde_json::Value::Null,
        "脚本失效 → marker undefined"
    );
    assert_eq!(out.exception, None);

    // re-enable → 恢复（marker 7）
    mgr.set_script_execution_disabled(id, false)
        .expect("enable");
    mgr.navigate(id, &marker_page())
        .expect("navigate (re-enabled)");
    let out = mgr
        .evaluate(id, "window.__marker", std::time::Duration::from_secs(5))
        .expect("evaluate marker (re-enabled)");
    assert_eq!(out.value, 7, "脚本恢复执行");

    let pdf = mgr
        .print_to_pdf(id, serde_json::json!({}))
        .expect("printToPDF");
    assert!(!pdf.is_empty(), "PDF 非空");
    assert_eq!(&pdf[..5], b"%PDF-", "PDF 头");

    mgr.set_device_metrics(
        id,
        serde_json::json!({ "width": 794, "height": 1123, "deviceScaleFactor": 2, "mobile": false }),
    )
    .expect("setViewport");
    let png = mgr
        .capture_screenshot(id, serde_json::json!({ "format": "png" }))
        .expect("screenshot");
    assert!(png.starts_with(&[0x89, b'P', b'N', b'G']), "PNG 魔数头");

    mgr.close_target(id).expect("close target");
    mgr.shutdown_join();
    assert!(
        t0.elapsed() < std::time::Duration::from_secs(60),
        "五腿应远快于 60s（不挂死）"
    );
    assert_eq!(mgr.live_instances(), 0, "shutdown 后实例应清零");
    let _ = std::fs::remove_dir_all(&root);
}

/// profile 根跨进程清扫（终审 #4 回归腿，unix-only：kill 探活原语平台限定）：
/// p<死pid> 整棵被清、p<自身 pid>（存活）保留。
#[test]
#[cfg(unix)]
fn sweep_stale_profile_roots_deletes_dead_keeps_live() {
    let dir = std::env::temp_dir().join(format!("oj-cdp-sweep-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir sweep root");
    // 死 pid：高位段探测确认不存在（kill≠0 且非 EPERM）的候选。
    let dead = (u32::MAX - 2000..u32::MAX)
        .find(|&c| !process_alive(c))
        .expect("高位段必有无进程 pid");
    let dead_dir = dir.join(format!("p{dead}"));
    let own_dir = dir.join(format!("p{}", std::process::id()));
    std::fs::create_dir_all(dead_dir.join("chrome-profile/inst-1")).expect("死根目录");
    std::fs::create_dir_all(&own_dir).expect("自身根目录");
    sweep_stale_profile_roots(&dir, std::process::id());
    assert!(!dead_dir.exists(), "死进程的 profile 根应被清扫");
    assert!(own_dir.exists(), "存活（自身）的 profile 根必须保留");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 并发双 launch 竞态腿（max_instances TOCTOU 回归）：max=1 下两线程先后 launch，
/// spawn+握手秒级窗口内不得双 spawn——至多一个成功。300ms 是**错峰**（保证 t1 已
/// 深入 spawn 窗口时 t2 才判定——非条件同步；断言对任意时序都成立）。
#[test]
#[ignore = "真 Chrome 集成腿：OJ_TEST_CHROME=1 时 cargo test --release -- --ignored"]
fn concurrent_launch_respects_max_instances() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !chrome_gate() {
        return;
    }
    let root = temp_root("race-launch");
    let mgr = ChromeManager::new(ChromeCfg::default(), root.clone()); // max_instances=1
    let t1 = {
        let m = mgr.clone();
        std::thread::spawn(move || m.launch())
    };
    std::thread::sleep(std::time::Duration::from_millis(300));
    let t2 = {
        let m = mgr.clone();
        std::thread::spawn(move || m.launch())
    };
    let r1 = t1.join().expect("t1 join");
    let r2 = t2.join().expect("t2 join");
    let ok = [r1, r2]
        .into_iter()
        .filter_map(Result::ok)
        .collect::<Vec<_>>();
    assert!(
        !ok.is_empty(),
        "至少一个 launch 应成功（gate 已确认有 Chrome）"
    );
    assert!(
        ok.len() <= 1,
        "max_instances=1 下并发双 launch 不得双 spawn: {ok:?}"
    );
    assert!(mgr.live_instances() <= 1, "live 计数不得超过 max_instances");
    mgr.shutdown_join();
    assert_eq!(mgr.live_instances(), 0);
    let _ = std::fs::remove_dir_all(&root);
}

/// 两实例并发 evaluate 不同值各自返回（Target 不串扰）。
#[test]
#[ignore = "真 Chrome 集成腿：OJ_TEST_CHROME=1 时 cargo test --release -- --ignored"]
fn concurrent_targets_no_crossfire() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !chrome_gate() {
        return;
    }
    let root = temp_root("concurrent");
    let cfg = ChromeCfg {
        max_instances: 2,
        ..Default::default()
    };
    let mgr = ChromeManager::new(cfg, root.clone());
    let a = mgr.launch().expect("launch a");
    let b = mgr.launch().expect("launch b");
    assert_ne!(a, b, "实例 id 应唯一");
    let ta = {
        let mgr = mgr.clone();
        std::thread::spawn(move || {
            mgr.evaluate(a, "2+2", std::time::Duration::from_secs(10))
                .expect("eval a")
        })
    };
    let tb = {
        let mgr = mgr.clone();
        std::thread::spawn(move || {
            mgr.evaluate(b, "3+3", std::time::Duration::from_secs(10))
                .expect("eval b")
        })
    };
    let (ra, rb) = (ta.join().expect("a thread"), tb.join().expect("b thread"));
    assert_eq!(ra.value, 4, "实例 A 各自返回");
    assert_eq!(rb.value, 6, "实例 B 各自返回");
    mgr.shutdown_join();
    assert_eq!(mgr.live_instances(), 0);
    let _ = std::fs::remove_dir_all(&root);
}

/// port 通道（tungstenite WS）真腿：与 pipe 同判定（launch/navigate/evaluate/pdf/
/// close/shutdown），`OJ_TEST_CHROME_PORT=1` 开启（双通道声明面：pipe 主路径之外
/// 的逃生口也必须真跑过一次）。
#[test]
#[ignore = "port 通道真腿：OJ_TEST_CHROME_PORT=1 时 cargo test --release -- --ignored"]
fn chrome_port_mode_legs() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if std::env::var("OJ_TEST_CHROME_PORT")
        .ok()
        .filter(|s| s == "1")
        .is_none()
    {
        eprintln!("skip: OJ_TEST_CHROME_PORT=1 未设");
        return;
    }
    if find_chrome().is_none() {
        eprintln!("skip: 系统无 Chrome");
        return;
    }
    let root = temp_root("port");
    let cfg = ChromeCfg {
        port_mode: true,
        ..Default::default()
    };
    let mgr = ChromeManager::new(cfg, root.clone());
    let id = mgr.launch().expect("launch (port)");
    mgr.navigate(id, &marker_page()).expect("navigate (port)");
    let out = mgr
        .evaluate(id, "1+1", std::time::Duration::from_secs(5))
        .expect("eval (port)");
    assert_eq!(out.value, 2);
    let pdf = mgr
        .print_to_pdf(id, serde_json::json!({}))
        .expect("pdf (port)");
    assert_eq!(&pdf[..5], b"%PDF-");
    mgr.close_target(id).expect("close (port)");
    mgr.shutdown_join();
    let _ = std::fs::remove_dir_all(&root);
}

// ===== T2：chrome.* JS 全局（Bridge + bootstrap 通道，REQ-U7a v0.1.153 P4）=====

use crate::bridge::{Bridge, Extras, InMemoryKV, RequestInfo, SchemaRegistry};

/// Frozen NoChrome copy (single source of truth: ChromeError::NoChrome Display).
const FROZEN_NO_CHROME: &str = "chrome: no Chrome/Chromium found (set chrome.path or CHROME_PATH)";

/// JS 通道 Bridge：Extras.chrome 注入 manager（与 work_bridge 同形，零模块表）。
fn chrome_bridge(mgr: Arc<ChromeManager>) -> Bridge {
    Bridge::with_dbs_and_loader(
        std::collections::HashMap::new(),
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
        None,
        Extras {
            chrome: Some(mgr),
            ..Default::default()
        },
    )
}

/// 无 Chrome env 下 `chrome.evaluate` reject 信封：kind 单值 "chrome" + 冻结文案。
/// env 隔离：测试内清 CHROME_PATH + 候选表注入假空表（candidates_override 注入点，
/// T1 未留 → 本任务补 cfg(test) 挂点）；ENV_LOCK 串行守卫（进程全局态）。
/// current_thread 测试 runtime：跨 await 持 std 锁无重入风险（work_run 同款注记）。
#[allow(clippy::await_holding_lock)]
#[tokio::test(flavor = "current_thread")]
async fn chrome_global_reachable_and_errors_frozen() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // 保存/恢复现场（开发者机器可能自带 CHROME_PATH；候选覆写表复位防污染他用例）。
    let saved_env = std::env::var("CHROME_PATH").ok();
    unsafe {
        std::env::remove_var("CHROME_PATH");
    }
    *candidates_override()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(Vec::new());
    let root = temp_root("js-nochrome");
    let mgr = ChromeManager::new(ChromeCfg::default(), root.clone());
    let b = chrome_bridge(mgr);
    let cap = b
        .run_with(
            r#"
            (async () => {
                const reached = typeof chrome === "object"
                    && typeof chrome.evaluate === "function"
                    && typeof chrome.navigate === "function"
                    && typeof chrome.printToPDF === "function"
                    && typeof chrome.setScriptExecutionDisabled === "function";
                let kind = null;
                let message = null;
                try { await chrome.evaluate("1"); }
                catch (e) { kind = e.kind; message = e.message; }
                json.ok({ reached, kind, message });
            })();
            "#,
            RequestInfo::default(),
        )
        .await
        .expect("run_with");
    let v: Value = serde_json::from_slice(&cap.body).expect("envelope");
    assert_eq!(v["code"], 0, "{}", v["msg"]);
    assert_eq!(v["data"]["reached"], true, "chrome 全局应可达: {v}");
    assert_eq!(
        v["data"]["kind"], "chrome",
        "reject 应为信封且 kind 冻结: {v}"
    );
    assert_eq!(
        v["data"]["message"], FROZEN_NO_CHROME,
        "文案应逐字冻结: {v}"
    );
    // 复位：候选表 + env 现场。
    *candidates_override()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
    match saved_env {
        Some(p) => unsafe { std::env::set_var("CHROME_PATH", p) },
        None => unsafe { std::env::remove_var("CHROME_PATH") },
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// 真 Chrome JS 通道往返腿（#[ignore] + OJ_TEST_CHROME 门，T1 真腿同门）：navigate
/// data: URL → evaluate("1+1") resolve 2。顺带实测 T2 决议 4：async op 内
/// spawn_blocking 在 current_thread 测试 runtime 的 tokio handle 可达性。
#[test]
#[ignore = "真 Chrome JS 通道腿：OJ_TEST_CHROME=1 时 cargo test --release -- --ignored"]
fn chrome_global_evaluate_roundtrip() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !chrome_gate() {
        return;
    }
    let root = temp_root("js-roundtrip");
    let mgr = ChromeManager::new(ChromeCfg::default(), root.clone());
    let b = chrome_bridge(mgr.clone());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let v = rt.block_on(async {
        let cap = b
            .run_with(
                r#"
                (async () => {
                    await chrome.navigate("data:text/html,<html><body>oj</body></html>");
                    const v = await chrome.evaluate("1+1");
                    await chrome.setScriptExecutionDisabled(true);
                    await chrome.setScriptExecutionDisabled(false);
                    const pdf = await chrome.printToPDF({});
                    await chrome.setViewport({ width: 794, height: 1123, deviceScaleFactor: 2, mobile: false });
                    const png = await chrome.screenshot({ format: "png" });
                    const pngHead = String.fromCharCode(...png.slice(1, 4));
                    json.ok({ v, pdfHead: String.fromCharCode(...pdf.slice(0, 5)), pngHead });
                })();
                "#,
                RequestInfo::default(),
            )
            .await
            .expect("run_with");
        let v: Value = serde_json::from_slice(&cap.body).expect("envelope");
        assert_eq!(v["code"], 0, "{}", v["msg"]);
        v["data"].clone()
    });
    assert_eq!(v["v"], 2, "evaluate 应 resolve JSON 值: {v}");
    assert_eq!(
        v["pngHead"], "PNG",
        "screenshot 应 resolve PNG Uint8Array: {v}"
    );
    assert_eq!(
        v["pdfHead"], "%PDF-",
        "printToPDF 应 resolve Uint8Array: {v}"
    );
    mgr.shutdown_join();
    let _ = std::fs::remove_dir_all(&root);
}

// ===== v0.1.154 遗留台账清理：帧层双修 + 取消墓碑 + worker 直测腿 =====

/// 容量归还（v0.1.154 隐患#1）：>8MiB 单消息解析完且 buf 已空 → 内部容量回落
/// （此前 256MiB PDF 级消息解析后 reader 缓冲数百 MiB 常驻到实例死亡）；归还后
/// 常规消息解析不受影响。
#[test]
fn frame_buffer_capacity_reclaimed_after_large_message() {
    let mut fb = FrameBuffer::new(IN_FLIGHT_CAP);
    let body = "a".repeat(9 * 1024 * 1024);
    let big = format!("{{\"id\":1,\"result\":{{\"v\":\"{body}\"}}}}");
    fb.feed(big.as_bytes());
    fb.feed(&[0]);
    let msg = fb.next_message().unwrap().expect("大消息应完整解析");
    assert_eq!(msg["id"], 1);
    assert_eq!(
        msg["result"]["v"].as_str().map(str::len),
        Some(9 * 1024 * 1024)
    );
    // 归落口径：buf 已空且容量超 8MiB 阈值 → 缩回阈值 + 余量以内（修复前 ≥ 9MiB+
    // 消息体量常驻——Vec capacity 随 feed 增长不归还）。
    assert!(
        fb.buf_capacity() <= 8 * 1024 * 1024 + 64 * 1024,
        "buf 已空且容量超阈值应归还，实测 {}",
        fb.buf_capacity()
    );
    // 常规消息后续解析正常（归还不得破坏后续帧）。
    fb.feed(br#"{"id":2,"result":{"ok":true}}"#);
    fb.feed(&[0]);
    let m2 = fb.next_message().unwrap().expect("归还后常规消息正常");
    assert_eq!(m2["id"], 2);
    assert_eq!(fb.next_message().unwrap(), None);
}

/// 扫描游标（v0.1.154 隐患#2）：两条 1MiB 消息拼接一次喂入 → 各自正确解析
/// （next_message 跨调用从上次扫描位续扫 NUL，不再每次从 0 重扫 O(n²)；行为钉：
/// O(n²) 不可直接断言，以「跨调用保留扫描位」实现 + 顺序解析正确性钉）；截断
/// 喂入游标停在安全位（无 NUL 前缀不重扫），补齐后照常产出。
#[test]
fn frame_buffer_cursor_no_rescan() {
    let mut fb = FrameBuffer::new(IN_FLIGHT_CAP);
    let mk = |id: u64| {
        let body = "a".repeat(1024 * 1024);
        let mut s = format!("{{\"id\":{id},\"result\":{{\"v\":\"{body}\"}}}}");
        s.push('\0');
        s
    };
    let mut both = mk(1);
    both.push_str(&mk(2));
    fb.feed(both.as_bytes());
    let m1 = fb.next_message().unwrap().expect("第一条");
    assert_eq!(m1["id"], 1);
    let m2 = fb
        .next_message()
        .unwrap()
        .expect("第二条（游标续扫不重扫）");
    assert_eq!(m2["id"], 2);
    assert_eq!(fb.next_message().unwrap(), None);
    // 截断喂入：无 NUL → 游标停安全位；补齐仍无 NUL → 不误切；NUL 到 → 照常产出。
    fb.feed(br#"{"id":3,"method":"Tar"#);
    assert_eq!(fb.next_message().unwrap(), None);
    fb.feed(br#"get","params":{}}"#);
    assert_eq!(fb.next_message().unwrap(), None, "补齐仍无 NUL");
    fb.feed(&[0]);
    let m3 = fb.next_message().unwrap().expect("截断补齐后完整");
    assert_eq!(m3["id"], 3);
    assert_eq!(fb.next_message().unwrap(), None);
}

/// 取消墓碑（v0.1.154 隐患#3）：mark_cancel 即移除内存条目（此前无应答条目滞留
/// 到实例死亡）并记入墓碑 FIFO；迟到响应同 id → 查墓碑丢弃、槽位无复活；墓碑
/// 超 cap（1024）淘汰最早（id 单调不复用——淘汰后迟到响应按未知 id 自然丢弃）。
#[test]
fn cancelled_entry_tombstone_drops_late_reply() {
    let slab = Arc::new(PendingSlab::new());
    slab.insert(1, 10);
    {
        let _g = PendingGuard::new(&slab, 1);
    }
    assert_eq!(
        slab.len(),
        0,
        "mark_cancel 应即时移除条目（无应答不滞留到实例死亡）"
    );
    // 迟到响应携带同 id：查墓碑 → 丢弃，槽位无复活。
    assert!(route_message(
        &slab,
        &serde_json::json!({ "id": 1, "result": { "late": 1 } })
    ));
    assert_eq!(slab.len(), 0, "迟到响应不得复活槽位");
    assert!(slab.take(1).is_none(), "取消槽位不可再取");
    // 墓碑 FIFO cap：1024 封顶，最早（id=1）淘汰、最新在队尾。
    let last = CANCELLED_TOMBSTONE_CAP as u64 + 1;
    for id in 2..=last {
        slab.insert(id, 10);
        slab.mark_cancel(id);
    }
    let tombs = slab.tombstones_snapshot();
    assert_eq!(tombs.len(), CANCELLED_TOMBSTONE_CAP, "墓碑应 cap 封顶");
    assert!(!tombs.contains(&1), "最早墓碑应被淘汰");
    assert_eq!(*tombs.last().expect("墓碑非空"), last, "最新墓碑在队尾");
    // 淘汰后的老 id 迟到响应按未知 id 自然丢弃（无副作用、不复活）。
    assert!(route_message(
        &slab,
        &serde_json::json!({ "id": 1, "result": {} })
    ));
    assert_eq!(slab.len(), 0);
}

// ===== worker 直测腿（worker isolate 全套 global 面：blob / chrome 经 Extras 装配）=====

use crate::bridge::blob::{LocalBlob, registry_with_default};
use crate::bridge::work_pool::{BridgeMake, WorkLimits, WorkPayload, WorkerManager};

/// 临时 worker entry（.js 直读不转译——无 transpile 计数器面，无需 TRANSPILE_TEST_LOCK）。
fn worker_entry_js(name: &str, body: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("oj-cdp-worker-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir worker entry dir");
    let p = dir.join(format!("{name}.js"));
    std::fs::write(&p, body).expect("write worker entry");
    p
}

fn worker_limits(budget_ms: u64) -> WorkLimits {
    WorkLimits {
        max_workers: 2,
        budget: std::time::Duration::from_millis(budget_ms),
        max_message_bytes: 1 << 20,
        max_slab_bytes: 8 * 1024 * 1024,
        idle_ttl: std::time::Duration::from_secs(60),
        default_heap: None,
    }
}

/// blob 装配的 worker Bridge 工厂（LocalBlob temp root；worker entry 内 blob.* 可用
/// ——worker make 每次新 Bridge 但共享同一存储根）。
fn worker_blob_make(root: std::path::PathBuf) -> BridgeMake {
    Arc::new(move || {
        Bridge::with_dbs_and_loader(
            std::collections::HashMap::new(),
            Arc::new(InMemoryKV::new()),
            SchemaRegistry::new(),
            false,
            None,
            Extras {
                blobs: Some(registry_with_default(Arc::new(
                    LocalBlob::new(&root, "/v1/api").expect("local blob"),
                ))),
                ..Default::default()
            },
        )
    })
}

/// worker entry 内 blob.writeChunks + `for await blob.readChunks` 往返（非
/// env-gated，LocalBlob 真装配）：两块上传 → chunkBytes=4 分块读回 → 拼接逐字节
/// 还原；blocks 数 = 短读收尾的 chunking 形状钉。
#[tokio::test(flavor = "current_thread")]
async fn worker_blob_chunks_leg() {
    let root = std::env::temp_dir().join(format!("oj-cdp-worker-blob-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("mkdir blob root");
    let mgr = WorkerManager::new(worker_blob_make(root.clone()), worker_limits(20_000));
    let entry = worker_entry_js(
        "blob-leg",
        r#"onmessage = async (e) => {
  const text = e.message.text;
  const data = new TextEncoder().encode(text);
  const w = await blob.writeChunks(e.message.key, [data.subarray(0, 8), data.subarray(8)]);
  const parts = [];
  for await (const c of blob.readChunks(e.message.key, { chunkBytes: 4 })) {
    parts.push(Array.from(c));
  }
  const back = new TextDecoder().decode(new Uint8Array(parts.flat()));
  postMessage({ bytes: w.bytes, ok: back === text, blocks: parts.length });
};"#,
    );
    let id = mgr.spawn(&entry, None).expect("spawn blob worker");
    let text = "oj-worker-blob-chunks-roundtrip";
    let ticket = mgr
        .post(
            id,
            WorkPayload {
                json: serde_json::json!({ "key": "leg-chunks.bin", "text": text }),
                bytes: None,
            },
            None,
        )
        .expect("post blob worker");
    let reply = tokio::time::timeout(std::time::Duration::from_secs(15), ticket.result())
        .await
        .expect("blob worker leg settle in 15s")
        .expect("reply envelope ok");
    assert_eq!(
        reply.json["bytes"],
        text.len() as u64,
        "writeChunks 字节数: {:?}",
        reply.json
    );
    assert_eq!(
        reply.json["ok"], true,
        "readChunks 拼接应逐字节还原: {:?}",
        reply.json
    );
    assert_eq!(
        reply.json["blocks"],
        text.len() / 4 + 1,
        "chunkBytes=4 短读收尾的分块数: {:?}",
        reply.json
    );
    mgr.shutdown_join();
    let _ = std::fs::remove_dir_all(&root);
}

/// worker entry 内 chrome.navigate + chrome.evaluate 行为值断言（#[ignore] +
/// OJ_TEST_CHROME 门，T1 真腿同门）：worker make 注入同一 ChromeManager →
/// evaluate("6*7") resolve 42。
#[tokio::test(flavor = "current_thread")]
#[ignore = "真 Chrome 集成腿：OJ_TEST_CHROME=1 时 cargo test --release -- --ignored"]
#[allow(clippy::await_holding_lock)]
async fn worker_chrome_evaluate_leg() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !chrome_gate() {
        return;
    }
    let root = temp_root("worker-chrome");
    let mgr = ChromeManager::new(ChromeCfg::default(), root.clone());
    let cm = mgr.clone();
    let make: BridgeMake = Arc::new(move || {
        Bridge::with_dbs_and_loader(
            std::collections::HashMap::new(),
            Arc::new(InMemoryKV::new()),
            SchemaRegistry::new(),
            false,
            None,
            Extras {
                chrome: Some(cm.clone()),
                ..Default::default()
            },
        )
    });
    let wm = WorkerManager::new(make, worker_limits(30_000));
    let entry = worker_entry_js(
        "chrome-leg",
        r#"onmessage = async () => {
  await chrome.navigate("data:text/html,<html><body>oj</body></html>");
  const v = await chrome.evaluate("6*7");
  postMessage({ v });
};"#,
    );
    let id = wm.spawn(&entry, None).expect("spawn chrome worker");
    let ticket = wm
        .post(
            id,
            WorkPayload {
                json: serde_json::json!({ "x": 1 }),
                bytes: None,
            },
            None,
        )
        .expect("post chrome worker");
    let reply = tokio::time::timeout(std::time::Duration::from_secs(25), ticket.result())
        .await
        .expect("chrome worker leg settle in 25s")
        .expect("reply envelope ok");
    assert_eq!(
        reply.json,
        serde_json::json!({ "v": 42 }),
        "worker 内 chrome.evaluate 应返回行为值: {:?}",
        reply.json
    );
    mgr.shutdown_join();
    wm.shutdown_join();
    let _ = std::fs::remove_dir_all(&root);
}
