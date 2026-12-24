use super::*;
#[cfg(unix)]
use std::io::Read;
#[cfg(unix)]
use std::os::unix::io::AsRawFd;

#[cfg(unix)]
const COV_FAKE_CHROME: &str = r###"#!/usr/bin/env python3
import base64, json, os, sys

fd3, fd4 = 3, 4
mode = next((a.split("=", 1)[1] for a in sys.argv[1:] if a.startswith("--oj-fake-mode=")), "ok")
buf = b""
t_seq = 0
s_seq = 0
stale_failed = False
ready_left = 0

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
        params = msg.get("params", {})
        url = params.get("url", "")
        expr = params.get("expression", "")
        result = {}
        if method == "Target.createTarget":
            t_seq += 1
            result = {"targetId": "cov-target-%d" % t_seq}
        elif method == "Target.attachToTarget":
            if mode == "attach_fail":
                send({"id": mid, "result": {}})
                continue
            s_seq += 1
            result = {"sessionId": "cov-session-%d" % s_seq}
        elif method == "Page.enable":
            result = {}
        elif method == "Page.navigate":
            if "STALE_FAIL" in url and not stale_failed:
                stale_failed = True
                send({"id": mid, "error": {"message": "stale tab"}})
                continue
            if "SLOW_READY" in url:
                ready_left = 2
            result = {"frameId": "cov-frame-1"}
        elif method == "Runtime.evaluate":
            if expr == "document.readyState":
                if ready_left > 0:
                    ready_left -= 1
                    result = {"result": {"value": "loading"}}
                else:
                    result = {"result": {"value": "complete"}}
            else:
                result = {"result": {"value": expr}}
        elif method == "Target.closeTarget":
            result = {"success": True}
        send({"id": mid, "result": result})
"###;

#[cfg(unix)]
fn cov_chrome(mode: &str) -> (std::sync::Arc<ChromeManager>, std::path::PathBuf) {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "oj-cdp-cov-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&root).unwrap();
    let script = root.join("fake-chrome.py");
    std::fs::write(&script, COV_FAKE_CHROME).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let cfg = ChromeCfg {
        path: Some(script.to_string_lossy().into_owned()),
        args: vec![format!("--oj-fake-mode={mode}")],
        ..Default::default()
    };
    (ChromeManager::new(cfg, root.clone()), root)
}

#[test]
fn chrome_error_display_all_variants() {
    assert!(ChromeError::NoChrome.to_string().contains("no Chrome"));
    assert_eq!(
        ChromeError::Launch("x".into()).to_string(),
        "chrome launch: x"
    );
    assert_eq!(
        ChromeError::Transport("t".into()).to_string(),
        "chrome transport: t"
    );
    assert_eq!(
        ChromeError::Timeout.to_string(),
        "chrome: operation timed out"
    );
    assert!(
        ChromeError::PayloadOverLimit {
            got: 1,
            limit: 8 << 20
        }
        .to_string()
        .contains("8MiB")
    );
    assert_eq!(
        ChromeError::TargetClosed.to_string(),
        "chrome: target closed"
    );
}

#[test]
#[cfg(unix)]
fn navigate_stale_reuse_residual_target_and_slow_ready_poll() {
    let (mgr, root) = cov_chrome("ok");
    let inst = mgr.launch().expect("launch");
    mgr.navigate(inst, "http://ok-1").expect("first navigate");
    mgr.navigate(inst, "http://example.test/STALE_FAIL")
        .expect("stale retry navigate");
    mgr.navigate(inst, "http://example.test/SLOW_READY")
        .expect("slow ready navigate");
    {
        let mut map = mgr.core.instances.lock().unwrap_or_else(|e| e.into_inner());
        let i = map.get_mut(&inst).unwrap();
        i.session = None;
        i.target = Some("leftover-target-9".into());
    }
    mgr.navigate(inst, "http://example.test/residual")
        .expect("residual navigate");
    mgr.close_target(inst).ok();
    mgr.shutdown_join();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
#[cfg(unix)]
fn create_tab_attach_missing_session_closes_new_target() {
    let (mgr, root) = cov_chrome("attach_fail");
    let inst = mgr.launch().expect("launch");
    let err = mgr.navigate(inst, "http://attach-fail.test/").unwrap_err();
    assert!(
        err.to_string().contains("sessionId") || err.to_string().contains("transport"),
        "{err}"
    );
    mgr.shutdown_join();
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
struct BadReader;
#[cfg(unix)]
impl Read for BadReader {
    fn read(&mut self, _b: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("read-err"))
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_current_and_stderr_tail_and_unix_pipe_helpers() {
    let (mgr, root) = cov_chrome("ok");
    let inst = mgr.launch().expect("launch");
    close_current(&mgr.core, 999999).await;
    {
        let mut map = mgr.core.instances.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = map.get_mut(&inst) {
            i.target = Some("close-cur-t".into());
        }
    }
    close_current(&mgr.core, inst).await;
    mgr.shutdown_join();
    let _ = std::fs::remove_dir_all(&root);

    let tail = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    spawn_stderr_tail(std::io::Cursor::new(vec![b'a'; 20_000]), tail.clone());
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        if tail.lock().unwrap().len() == 8192 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(tail.lock().unwrap().len(), 8192);
    let t2 = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    spawn_stderr_tail(BadReader, t2);
    std::thread::sleep(Duration::from_millis(20));

    unix_pipe::child_dup2(-1, -1, &[]).unwrap_err();
    let (pr, pw) = unix_pipe::pipe_pair().unwrap();
    unix_pipe::child_dup2(pr.as_raw_fd(), -1, &[]).unwrap_err();
    unix_pipe::set_nonblocking(&pr).unwrap();
    drop(pw);
}
