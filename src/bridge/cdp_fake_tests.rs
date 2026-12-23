//! 假 Chrome CDP peer（--remote-debugging-pipe / fd3+fd4）驱动 ChromeManager 全协议面。
//! 不依赖真 Chrome / env / 端口，CI 与覆盖率可确定性跑通 launch → navigate →
//! evaluate → pdf → screenshot → viewport → script toggle → close → shutdown。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::json;

use super::cdp::{ChromeCfg, ChromeError, ChromeManager, EvalOutcome};

static SEQ: AtomicU64 = AtomicU64::new(0);

/// 假 Chrome 脚本：fd3 读 NUL 分隔 JSON-RPC 命令，fd4 写 NUL 分隔响应。
/// 脚本内建 `mode` 由命令行参数传入（tests 通过 cfg.args 指定），便于注入错误路径。
const FAKE_CHROME: &str = r#"#!/usr/bin/env python3
import base64, json, os, sys

fd3, fd4 = 3, 4
mode = next((a.split("=", 1)[1] for a in sys.argv[1:] if a.startswith("--oj-fake-mode=")), "ok")
buf = b""

def send(obj):
    data = json.dumps(obj).encode() + b"\0"
    view = memoryview(data)
    while view:
        n = os.write(fd4, view)
        view = view[n:]

while True:
    chunk = os.read(fd3, 65536)
    if not chunk:
        break
    buf += chunk
    while b"\0" in buf:
        raw, buf = buf.split(b"\0", 1)
        if not raw:
            continue
        msg = json.loads(raw)
        mid = msg.get("id")
        if mid is None:
            continue
        method = msg.get("method", "")
        expr = msg.get("params", {}).get("expression", "")
        result = {}
        if method == "Target.createTarget":
            result = {"targetId": "fake-target-1"}
        elif method == "Target.attachToTarget":
            if mode == "attach_fail":
                send({"id": mid, "result": {}})
                continue
            result = {"sessionId": "fake-session-1"}
        elif method == "Page.enable":
            result = {}
        elif method == "Page.navigate":
            if mode == "navigate_fail":
                send({"id": mid, "error": {"message": "navigate failed"}})
                continue
            result = {"frameId": "fake-frame-1"}
        elif method == "Runtime.evaluate":
            expr = msg.get("params", {}).get("expression", "")
            if mode == "eval_exception" and expr != "document.readyState":
                send({"id": mid, "result": {"exceptionDetails": {"text": "boom"}}})
                continue
            if mode == "eval_huge" and expr != "document.readyState":
                send({"id": mid, "result": {"result": {"value": "x" * (12 * 1024 * 1024)}}})
                continue
            if expr == "document.readyState":
                result = {"result": {"value": "complete"}}
            elif expr == "1+1":
                result = {"result": {"value": 2}}
            else:
                result = {"result": {"value": expr}}
        elif method == "Page.printToPDF":
            if mode == "pdf_bad_data":
                result = {"data": "!!!not-base64!!!"}
            elif mode == "pdf_missing_data":
                result = {}
            else:
                result = {"data": base64.b64encode(b"%PDF-1.4 fake").decode()}
        elif method == "Page.captureScreenshot":
            if mode == "screenshot_missing_data":
                result = {}
            elif mode == "screenshot_bad_data":
                result = {"data": "!!!"}
            else:
                result = {"data": base64.b64encode(b"\x89PNG fake").decode()}
        elif method.startswith("Emulation."):
            result = {}
        elif method == "Target.closeTarget":
            result = {"success": True}
        send({"id": mid, "result": result})
        if mode == "corrupt" and expr == "corrupt_me":
            os.write(fd4, b"not-json\0")
"#;

struct FakeChrome {
    mgr: std::sync::Arc<ChromeManager>,
    root: PathBuf,
}

impl FakeChrome {
    fn new(mode: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "oj-fake-chrome-{}",
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&root).unwrap();
        let script = root.join("fake-chrome.py");
        std::fs::write(&script, FAKE_CHROME).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let cfg = ChromeCfg {
            path: Some(script.to_string_lossy().into_owned()),
            args: vec![format!("--oj-fake-mode={mode}")],
            ..Default::default()
        };
        let mgr = ChromeManager::new(cfg, root.clone());
        Self { mgr, root }
    }
}

impl Drop for FakeChrome {
    fn drop(&mut self) {
        self.mgr.shutdown_join();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
#[cfg(unix)]
fn fake_chrome_full_gateway_lifecycle() {
    let f = FakeChrome::new("ok");
    let inst = f.mgr.launch().expect("launch fake chrome");
    assert_eq!(f.mgr.live_instances(), 1);
    assert_eq!(f.mgr.ensure_active().unwrap(), inst);

    f.mgr.navigate(inst, "data:text/html,hello").unwrap();
    // 二次 navigate 复用当前 tab（Page.navigate 分支）
    f.mgr.navigate(inst, "data:text/html,world").unwrap();

    let out: EvalOutcome = f.mgr.evaluate(inst, "1+1", Duration::from_secs(5)).unwrap();
    assert_eq!(out.value, json!(2));
    assert!(out.exception.is_none());

    let pdf = f.mgr.print_to_pdf(inst, json!({})).unwrap();
    assert!(pdf.starts_with(b"%PDF-1.4"));
    let png = f.mgr.capture_screenshot(inst, json!({})).unwrap();
    assert!(png.starts_with(b"\x89PNG"));

    f.mgr
        .set_device_metrics(inst, json!({"width": 800, "height": 600}))
        .unwrap();
    f.mgr.set_script_execution_disabled(inst, true).unwrap();
    f.mgr.close_target(inst).unwrap();
    // 关掉 tab 后 evaluate 会重建 session（ensure_session 分支）
    let out: EvalOutcome = f.mgr.evaluate(inst, "2+2", Duration::from_secs(5)).unwrap();
    assert_eq!(out.value, json!("2+2"));
}

#[test]
#[cfg(unix)]
fn fake_chrome_eval_exception_and_payload_cap() {
    let f = FakeChrome::new("eval_exception");
    let inst = f.mgr.launch().unwrap();
    let out = f
        .mgr
        .evaluate(inst, "throw 1", Duration::from_secs(5))
        .unwrap();
    assert_eq!(out.exception.as_deref(), Some("boom"));
}

#[test]
#[cfg(unix)]
fn fake_chrome_eval_payload_over_limit() {
    let f = FakeChrome::new("eval_huge");
    let inst = f.mgr.launch().unwrap();
    let err = f
        .mgr
        .evaluate(inst, "big()", Duration::from_secs(5))
        .unwrap_err();
    assert!(matches!(err, ChromeError::PayloadOverLimit { .. }), "{err}");
}

#[test]
#[cfg(unix)]
fn fake_chrome_navigate_failure_falls_back_to_new_tab() {
    let f = FakeChrome::new("navigate_fail");
    let inst = f.mgr.launch().unwrap();
    // 首次 navigate 无 session → create_tab(about:blank) 成功；readyState complete。
    f.mgr.navigate(inst, "data:text/html,hello").unwrap();
    // 二次 navigate 的 Page.navigate 失败 → 关旧 tab + create_tab 重建。
    f.mgr.navigate(inst, "data:text/html,world").unwrap();
}

#[test]
#[cfg(unix)]
fn fake_chrome_attach_failure_closes_orphan_target() {
    let f = FakeChrome::new("attach_fail");
    let inst = f.mgr.launch().unwrap();
    let err = f.mgr.set_device_metrics(inst, json!({})).unwrap_err();
    assert!(matches!(err, ChromeError::Transport(_)), "{err}");
    assert!(err.to_string().contains("attachToTarget missing sessionId"));
}

#[test]
#[cfg(unix)]
fn fake_chrome_pdf_and_screenshot_error_paths() {
    for mode in [
        "pdf_bad_data",
        "pdf_missing_data",
        "screenshot_missing_data",
        "screenshot_bad_data",
    ] {
        let f = FakeChrome::new(mode);
        let inst = f.mgr.launch().unwrap();
        if mode.starts_with("pdf") {
            assert!(f.mgr.print_to_pdf(inst, json!({})).is_err(), "{mode}");
        } else {
            assert!(f.mgr.capture_screenshot(inst, json!({})).is_err(), "{mode}");
        }
    }
}

#[test]
#[cfg(unix)]
fn fake_chrome_corrupt_frame_marks_instance_dead() {
    let f = FakeChrome::new("corrupt");
    let inst = f.mgr.launch().unwrap();
    // 先完成正常建会话，再让 peer 吐非法 JSON → reader 判传输死亡并摘除实例。
    assert_eq!(
        f.mgr
            .evaluate(inst, "1+1", Duration::from_secs(2))
            .unwrap()
            .value,
        json!(2)
    );
    let _ = f.mgr.evaluate(inst, "corrupt_me", Duration::from_secs(2));
    assert_eq!(f.mgr.live_instances(), 0);
}

#[tokio::test(flavor = "current_thread")]
#[cfg(unix)]
async fn fake_chrome_js_gateway_six_ops() {
    use crate::bridge::runtime::run_to_completion;
    use crate::bridge::{Bridge, Extras, InMemoryKV, SchemaRegistry};
    use serde_json::Value;

    let f = FakeChrome::new("ok");
    let bridge = Bridge::with_dbs_and_loader(
        Default::default(),
        std::sync::Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
        None,
        Extras {
            chrome: Some(f.mgr.clone()),
            ..Default::default()
        },
    );
    let pool = crate::bridge::runtime::RuntimePool::new(
        bridge.stable(),
        false,
        std::sync::Arc::new(crate::bridge::runtime::KillSwitch::default()),
    );
    let mut rt = pool.checkout().await.unwrap();
    let src = r#"
      (async () => {
      await chrome.navigate("data:text/html,hi");
      const v = await chrome.evaluate("1+1");
      const pdf = await chrome.printToPDF({});
      const png = await chrome.screenshot({});
      await chrome.setViewport({width: 640, height: 480});
      await chrome.setScriptExecutionDisabled(true);
      json.ok({ v, pdfLen: pdf.length, pngLen: png.length });
      })();
    "#;
    run_to_completion(&mut rt, "chrome_gateway.js", src.to_string())
        .await
        .unwrap();
    let v: Value = {
        let op_state = crate::bridge::runtime::op_state(&rt);
        let g = op_state.borrow();
        serde_json::from_slice(
            &g.borrow::<crate::bridge::ReqState>()
                .response
                .clone()
                .unwrap(),
        )
        .unwrap()
    };
    assert_eq!(v["data"]["v"], json!(2));
    assert!(v["data"]["pdfLen"].as_u64().unwrap() > 0);
    assert!(v["data"]["pngLen"].as_u64().unwrap() > 0);
}

/// 原始 fd 辅助（仅自证 fake peer 协议形态：写端 NUL 分段可解析）。
#[test]
fn fake_chrome_protocol_framing_shape() {
    use super::cdp::FrameBuffer;
    let mut fb = FrameBuffer::new(1024 * 1024);
    fb.feed(b"{\"id\":1}\0{\"id\":2}\0");
    assert_eq!(fb.next_message().unwrap(), Some(json!({"id": 1})));
    assert_eq!(fb.next_message().unwrap(), Some(json!({"id": 2})));
    assert!(fb.next_message().unwrap().is_none());
}

#[test]
#[cfg(unix)]
fn fake_chrome_no_chrome_and_bad_executable() {
    use super::cdp::{candidates_override, find_chrome};
    // 与 cdp_tests ENV_LOCK 同锁：候选覆写表与 CHROME_PATH 为进程全局态。
    let _guard = super::cdp::tests::ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    // 空候选表 + 无 CHROME_PATH → NoChrome（与 cdp_tests ENV_LOCK 串行，不在并行下改 env）。
    let saved = std::env::var("CHROME_PATH").ok();
    unsafe { std::env::remove_var("CHROME_PATH") };
    *candidates_override()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(Vec::new());
    let root = std::env::temp_dir().join(format!("oj-cdp-nomgr-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let mgr = ChromeManager::new(ChromeCfg::default(), root.clone());
    assert_eq!(find_chrome(), None);
    assert_eq!(mgr.launch().unwrap_err(), ChromeError::NoChrome);
    *candidates_override()
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
    match saved {
        Some(p) => unsafe { std::env::set_var("CHROME_PATH", p) },
        None => unsafe { std::env::remove_var("CHROME_PATH") },
    }

    // 显式不可执行路径 → 3 次重拉后 Launch 错误（覆盖退避 + sweep_profile + spawn 失败回收）。
    let bad = ChromeManager::new(
        ChromeCfg {
            path: Some("/nonexistent/oj-no-such-chrome".into()),
            ..Default::default()
        },
        root.clone(),
    );
    let err = bad.launch().unwrap_err();
    assert!(matches!(err, ChromeError::Launch(_)), "{err}");
    assert!(err.to_string().contains("after 3 attempts"), "{err}");
    assert_eq!(bad.live_instances(), 0);
    mgr.shutdown_join();
    bad.shutdown_join();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[cfg(unix)]
fn fake_chrome_max_instances_and_shutdown_idempotent() {
    let root = std::env::temp_dir().join(format!("oj-cdp-max-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let script = root.join("fake-chrome.py");
    std::fs::write(&script, FAKE_CHROME).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mgr = ChromeManager::new(
        ChromeCfg {
            path: Some(script.to_string_lossy().into_owned()),
            max_instances: 1,
            ..Default::default()
        },
        root.clone(),
    );
    let a = mgr.launch().unwrap();
    let err = mgr.launch().unwrap_err();
    assert!(matches!(err, ChromeError::Launch(_)), "{err}");
    assert_eq!(mgr.ensure_active().unwrap(), a);
    mgr.close_target(a).unwrap();
    assert!(mgr.evaluate(a, "1+1", Duration::from_secs(2)).is_ok());
    // 幂等 shutdown 后实例归零，继续操作返回错误。
    mgr.shutdown_join();
    mgr.shutdown_join();
    assert_eq!(mgr.live_instances(), 0);
    assert!(mgr.evaluate(a, "1+1", Duration::from_secs(1)).is_err());
    let _ = std::fs::remove_dir_all(&root);
}

/// port 模式假 Chrome：stderr 打印 `DevTools listening on ws://...`（可选坏形态），
/// 随后持续保活，让宿主解析 URL 并与测试侧 WS peer 握手。
const FAKE_CHROME_PORT: &str = r#"#!/usr/bin/env python3
import sys, time
mode = next((a.split("=", 1)[1] for a in sys.argv[1:] if a.startswith("--oj-fake-mode=")), "ok")
port = next((a.split("=", 1)[1] for a in sys.argv[1:] if a.startswith("--oj-fake-port=")), "1")
if mode == "no_url":
    sys.stderr.write("chrome: failed to open devtools\n")
    sys.stderr.flush()
    sys.exit(2)
sys.stderr.write("noise before\n")
sys.stderr.write("DevTools listening on ws://127.0.0.1:" + port + "/devtools/browser/fake-uuid\n")
sys.stderr.flush()
# 持续保活 + 排空 stderr；宿主会杀进程组收尸。
while True:
    time.sleep(0.2)
"#;

fn port_fake_cfg(root: &std::path::Path, mode: &str, port: u16) -> ChromeCfg {
    let script = root.join("fake-chrome-port.py");
    std::fs::write(&script, FAKE_CHROME_PORT).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    ChromeCfg {
        path: Some(script.to_string_lossy().into_owned()),
        args: vec![
            format!("--oj-fake-mode={mode}"),
            format!("--oj-fake-port={port}"),
        ],
        port_mode: true,
        ..Default::default()
    }
}

/// 测试侧 CDP WS peer：接受 tungstenite 握手，按方法回声 CDP 结果。
async fn serve_cdp_ws(listener: tokio::net::TcpListener) {
    use futures::{SinkExt, StreamExt};
    let (stream, _) = listener.accept().await.unwrap();
    let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
    let (mut sink, mut source) = ws.split();
    while let Some(Ok(msg)) = source.next().await {
        let Ok(text) = msg.into_text() else { continue };
        let Ok(req) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let Some(id) = req.get("id").cloned() else {
            continue;
        };
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let result = match method {
            "Target.createTarget" => json!({"targetId": "port-target"}),
            "Target.attachToTarget" => json!({"sessionId": "port-session"}),
            "Runtime.evaluate" => {
                let expr = req["params"]["expression"].as_str().unwrap_or("");
                let value = if expr == "document.readyState" {
                    "complete".to_string()
                } else {
                    expr.to_string()
                };
                json!({"result": {"value": value}})
            }
            _ => json!({}),
        };
        if sink
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({"id": id, "result": result}).to_string().into(),
            ))
            .await
            .is_err()
        {
            break;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg(unix)]
async fn fake_chrome_port_mode_full_evaluate() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let peer = tokio::spawn(serve_cdp_ws(listener));
    let root = std::env::temp_dir().join(format!(
        "oj-cdp-port-{}",
        SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&root).unwrap();
    let cfg = port_fake_cfg(&root, "ok", port);
    let mgr = std::sync::Arc::new(ChromeManager::new(cfg, root.clone()));
    // launch / evaluate 是同步阻塞 API，放阻塞池避免占住 reactor 线程。
    let mgr2 = mgr.clone();
    let out = tokio::task::spawn_blocking(move || {
        let inst = mgr2.launch().unwrap();
        mgr2.evaluate(inst, "port+ok", Duration::from_secs(5))
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(mgr.live_instances(), 1);
    assert_eq!(out.value, json!("port+ok"));
    mgr.shutdown_join();
    let _ = peer.await;
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[cfg(unix)]
fn fake_chrome_port_mode_no_url_error() {
    let root = std::env::temp_dir().join(format!(
        "oj-cdp-port-err-{}",
        SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&root).unwrap();
    let cfg = port_fake_cfg(&root, "no_url", 1);
    let mgr = ChromeManager::new(cfg, root.clone());
    let err = mgr.launch().unwrap_err();
    assert!(matches!(err, ChromeError::Launch(_)), "{err}");
    assert!(err.to_string().contains("after 3 attempts"), "{err}");
    assert!(
        err.to_string()
            .contains("last stderr: chrome: failed to open devtools"),
        "{err}"
    );
    assert_eq!(mgr.live_instances(), 0);
    mgr.shutdown_join();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[cfg(unix)]
fn fake_chrome_port_mode_ws_connect_failure() {
    let root = std::env::temp_dir().join(format!(
        "oj-cdp-port-ws-{}",
        SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&root).unwrap();
    // 占一个未监听端口：URL 解析成功，但 tungstenite 握手失败 → start_on_pump 错误路径。
    let cfg = port_fake_cfg(&root, "ok", 1);
    let mgr = ChromeManager::new(cfg, root.clone());
    let err = mgr.launch().unwrap_err();
    assert!(matches!(err, ChromeError::Launch(_)), "{err}");
    assert!(err.to_string().contains("after 3 attempts"), "{err}");
    assert_eq!(mgr.live_instances(), 0);
    mgr.shutdown_join();
    let _ = std::fs::remove_dir_all(&root);
}
