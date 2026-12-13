//! v0.2.0 Windows supervisor 滚动换代与 Job Object 回收 BDD 子进程测试（Windows CI 执行）。

#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

struct TmpDir(PathBuf);
impl TmpDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("oj-sup-win-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}
impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Guard(Child);
impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn wait_http(port: u16, deadline: Duration) -> serde_json::Value {
    let url = format!("http://127.0.0.1:{port}/v1/api/ping/");
    let client = reqwest::Client::new();
    let start = Instant::now();
    loop {
        if let Ok(resp) = client.get(&url).send().await
            && resp.status().is_success()
        {
            return resp.json().await.unwrap();
        }
        assert!(start.elapsed() < deadline, "HTTP {url} not ready");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn child_pids(parent: u32) -> Vec<u32> {
    use std::mem::{size_of, zeroed};
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };

    // 直接读内核进程快照：避免每 100ms 起 PowerShell 调 WMI（高负载下 Get-CimInstance
    // 偶发空结果/失败，且原实现丢弃 stderr 会把查询失败误报为无子进程 []）。
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        assert!(
            snap != INVALID_HANDLE_VALUE,
            "CreateToolhelp32Snapshot: {}",
            std::io::Error::last_os_error()
        );
        let mut entry: PROCESSENTRY32W = zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut out = Vec::new();
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                if entry.th32ParentProcessID == parent {
                    out.push(entry.th32ProcessID);
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
        out
    }
}

fn write_fixture(dir: &Path, port: u16, workers: usize, mark: &str) {
    let api = dir.join("api/ping");
    std::fs::create_dir_all(&api).unwrap();
    std::fs::write(
        api.join("manifest.yaml"),
        "name: ping\ndesc: test module\nversion: 0.1.0\n",
    )
    .unwrap();
    std::fs::write(
        api.join("api.ts"),
        "function get() { json.ok({ mark: vars.get('MARK') ?? 'none' }); }\nexport default { get };\n",
    )
    .unwrap();
    let now = serve::test_support::now_secs();
    let mut server = only_js::config::ServerCfg {
        host: "127.0.0.1".into(),
        port,
        reload_api: true,
        worker_processes: workers,
        pool_size: 2,
        ..Default::default()
    };
    serve::test_support::write_cert_into(&mut server, dir, now.saturating_sub(3600), now + 86_400);
    let yaml = format!(
        "server:\n  host: 127.0.0.1\n  port: {port}\n  reload_api: true\n  worker_processes: {workers}\n  pool_size: 2\n  timeout: 30s\n  max_upload_bytes: 1048576\n  logs_max_m: 10\n  logs_keep_files: 2\n  public_key_path: {}\n  certificate_path: {}\ndb:\n  default: {}\nvars:\n  MARK: {mark}\nmounts:\n  - prefix: /v1/api\n    api: {}\n",
        server.public_key_path,
        server.certificate_path,
        oj_plugin_ffi::path_util::sqlite_file_dsn(&dir.join("app.db")),
        dir.join("api").display()
    );
    std::fs::write(dir.join("config.yaml"), yaml).unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn given_windows_supervisor_when_rollout_and_sigkill_then_handles_and_children_cleaned_up() {
    // Given: YAML 配置 + 2 个 worker
    let tmp = TmpDir::new("roll");
    let port = free_port();
    write_fixture(&tmp.0, port, 2, "v1");
    let mut child = Guard(
        Command::new(env!("CARGO_BIN_EXE_oj"))
            .arg("serve")
            .arg("-c")
            .arg(tmp.0.join("config.yaml"))
            .arg("--api-path")
            .arg(tmp.0.join("api"))
            .spawn()
            .unwrap(),
    );
    let sup_pid = child.0.id();
    let client = reqwest::Client::new();
    assert_eq!(
        wait_http(port, Duration::from_secs(45)).await["data"]["mark"],
        "v1"
    );
    let start = Instant::now();
    let initial = loop {
        let pids = child_pids(sup_pid);
        if pids.len() == 2 {
            break pids;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{pids:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };

    // When: 修改配置并触发滚动换代，随后强杀其中一个新 worker
    write_fixture(&tmp.0, port, 2, "v2");
    let resp = client
        .post(format!(
            "http://127.0.0.1:{port}/v1/api/_system/config?force=1"
        ))
        .body("")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let rolled = loop {
        let pids = child_pids(sup_pid);
        if pids.len() == 2 && pids.iter().all(|p| !initial.contains(p)) {
            break pids;
        }
        assert!(
            start.elapsed() < Duration::from_secs(40),
            "roll timeout: {pids:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(
        wait_http(port, Duration::from_secs(5)).await["data"]["mark"],
        "v2"
    );
    Command::new("taskkill")
        .args(["/F", "/PID", &rolled[0].to_string()])
        .output()
        .unwrap();
    let start = Instant::now();
    loop {
        let pids = child_pids(sup_pid);
        if pids.len() == 2 && !pids.contains(&rolled[0]) {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "respawn timeout");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Then: 停 supervisor 后无孤儿 worker 残留
    let _ = child.0.kill();
    let _ = child.0.wait();
    let start = Instant::now();
    while !child_pids(sup_pid).is_empty() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "orphan workers left"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
