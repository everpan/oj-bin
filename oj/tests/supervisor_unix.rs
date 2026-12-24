//! v0.2.0 Unix supervisor 多 worker 与稳态崩溃自愈 BDD 子进程测试。

#![cfg(unix)]

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn write_yaml_config(
    dir: &Path,
    port: u16,
    workers: usize,
    mark: &str,
    api_dir: &Path,
    db_path: &Path,
) -> std::io::Result<()> {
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
        oj_plugin_ffi::path_util::sqlite_file_dsn(db_path),
        api_dir.display()
    );
    std::fs::write(dir.join("config.yaml"), yaml)
}

fn write_ping_module(api_root: &Path) {
    let api = api_root.join("ping");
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
}

struct TmpDir(std::path::PathBuf);
impl TmpDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("oj-sup-{tag}-{}", std::process::id()));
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

fn child_pids(parent: u32) -> Vec<u32> {
    let out = Command::new("pgrep")
        .arg("-P")
        .arg(parent.to_string())
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect()
}

/// 等 supervisor 打印初始 `oj serve listening on`：该行在初始全部 `respawn_slot`
/// 完成（各槽已 Ready）之后才输出。只看 `child_pids` 数量只能证明进程已 fork，
/// 高负载下 worker 还没读完 manifests.yaml，此时改锁会让初始 boot 失败拖垮 supervisor。
fn wait_initial_listening(child: &mut Child) {
    let stdout = child.stdout.take().expect("supervisor stdout piped");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let ready = line.contains("oj serve listening on");
                    if tx.send(ready).is_err() || ready {
                        break;
                    }
                }
            }
        }
        let mut buf = [0u8; 8192];
        while matches!(reader.read(&mut buf), Ok(n) if n > 0) {}
    });
    loop {
        match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(true) => return,
            Ok(false) => continue,
            Err(e) => panic!("supervisor initial listening wait failed: {e}"),
        }
    }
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
        assert!(
            start.elapsed() < deadline,
            "HTTP {url} not ready before deadline"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn given_worker_processes_3_when_sigkill_one_slot_then_only_that_slot_respawns() {
    // Given: SQLite DSN 配置源，空表首启从 config_dir/config.yaml 导入，worker_processes=3
    let tmp = TmpDir::new("respawn");
    let api = tmp.0.join("api/ping");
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
    let mut server = only_js::config::ServerCfg {
        host: "127.0.0.1".into(),
        port: free_port(),
        reload_api: true,
        worker_processes: 3,
        pool_size: 2,
        ..Default::default()
    };
    let now = serve::test_support::now_secs();
    serve::test_support::write_cert_into(
        &mut server,
        &tmp.0,
        now.saturating_sub(3600),
        now + 86_400,
    );
    // ServerCfg 无 Serialize，用 YAML 模板拼装
    let yaml = format!(
        "server:\n  host: 127.0.0.1\n  port: {}\n  reload_api: true\n  worker_processes: 3\n  pool_size: 2\n  timeout: 30s\n  max_upload_bytes: 1048576\n  logs_max_m: 10\n  logs_keep_files: 2\n  public_key_path: {}\n  certificate_path: {}\ndb:\n  default: {}\nvars:\n  MARK: v1\nmounts:\n  - prefix: /v1/api\n    api: {}\n",
        server.port,
        server.public_key_path,
        server.certificate_path,
        oj_plugin_ffi::path_util::sqlite_file_dsn(&tmp.0.join("app.db")),
        tmp.0.join("api").display()
    );
    std::fs::write(tmp.0.join("config.yaml"), yaml).unwrap();

    // When: 以 DSN 启动 `oj serve` 并等待 3 个 worker 全部就位
    let mut child = Guard(
        Command::new(env!("CARGO_BIN_EXE_oj"))
            .arg("serve")
            .arg("-c")
            .arg(format!("sqlite://{}", tmp.0.join("cfg.db").display()))
            .arg("--api-path")
            .arg(tmp.0.join("api"))
            .env("OJ_CONFIG_DIR", &tmp.0)
            .spawn()
            .unwrap(),
    );
    let sup_pid = child.0.id();
    let body = wait_http(server.port, Duration::from_secs(30)).await;
    assert_eq!(body["data"]["mark"], "v1");

    let start = Instant::now();
    let initial = loop {
        let pids = child_pids(sup_pid);
        if pids.len() == 3 {
            break pids;
        }
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "expected 3 workers, got {pids:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    // And: 强杀其中一个非 0 号槽位
    let victim = *initial.last().unwrap();
    unsafe { libc::kill(victim as i32, libc::SIGKILL) };

    // Then: 仅补员一个新 PID，HTTP 全程可服务，且 _oj_config 已建表
    let start = Instant::now();
    loop {
        let pids = child_pids(sup_pid);
        if pids.len() == 3 && !pids.contains(&victim) {
            assert!(pids.iter().any(|p| initial.contains(p)));
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "worker not respawned: {pids:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let after = wait_http(server.port, Duration::from_secs(5)).await;
    assert_eq!(after["data"]["mark"], "v1");
    assert!(Path::new(&tmp.0.join("cfg.db")).exists());

    // When: 停机 supervisor
    let _ = child.0.kill();
    let _ = child.0.wait();
    let start = Instant::now();
    while !child_pids(sup_pid).is_empty() {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "orphan workers left"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn given_yaml_mode_supervisor_when_idle_then_process_survives_and_loopback_write_recovers() {
    // U11 回归防护（YAML 形态）：空闲 >2s 曾致 supervisor 优雅停机 exit 0。
    // auth 未配 → 回环写豁免，POST ?force=1 直接触发换代验证事件流恢复。
    // Given: YAML 文件 + 默认 supervisor，2 个 worker
    let tmp = TmpDir::new("idle");
    let api_root = tmp.0.join("api");
    write_ping_module(&api_root);
    let port = free_port();
    write_yaml_config(&tmp.0, port, 2, "v1", &api_root, &tmp.0.join("app.db")).unwrap();
    let mut child = Guard(
        Command::new(env!("CARGO_BIN_EXE_oj"))
            .arg("serve")
            .arg("-c")
            .arg(tmp.0.join("config.yaml"))
            .arg("--api-path")
            .arg(&api_root)
            .spawn()
            .unwrap(),
    );
    assert_eq!(
        wait_http(port, Duration::from_secs(30)).await["data"]["mark"],
        "v1"
    );

    // When: 静置 7 秒不发任何请求
    tokio::time::sleep(Duration::from_secs(7)).await;

    // Then: 进程存活（回归前 ~2s 即退出）、health 200、回环写仍成功（事件流恢复）
    assert!(
        child.0.try_wait().unwrap().is_none(),
        "supervisor exited while idle (U11 regression)"
    );
    let c = reqwest::Client::new();
    let health = c
        .get(format!("http://127.0.0.1:{port}/v1/api/health"))
        .send()
        .await
        .unwrap();
    assert!(health.status().is_success(), "health: {}", health.status());
    let resp = c
        .post(format!(
            "http://127.0.0.1:{port}/v1/api/_system/config?force=1"
        ))
        .body("")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200, "{:?}", resp.text().await);
}

#[tokio::test(flavor = "current_thread")]
async fn given_yaml_mode_with_supervisor_when_apply_zero_config_then_slots_roll_with_zero_dropped_requests()
 {
    // Given: YAML 文件 + 默认 supervisor 模式，2 个 worker 运行 MARK=v1
    let tmp = TmpDir::new("roll");
    let api_root = tmp.0.join("api");
    write_ping_module(&api_root);
    let port = free_port();
    write_yaml_config(&tmp.0, port, 2, "v1", &api_root, &tmp.0.join("app.db")).unwrap();
    let child = Guard(
        Command::new(env!("CARGO_BIN_EXE_oj"))
            .arg("serve")
            .arg("-c")
            .arg(tmp.0.join("config.yaml"))
            .arg("--api-path")
            .arg(&api_root)
            .spawn()
            .unwrap(),
    );
    let sup_pid = child.0.id();
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{port}/v1/api/ping/");
    assert_eq!(
        wait_http(port, Duration::from_secs(30)).await["data"]["mark"],
        "v1"
    );
    let start = Instant::now();
    let old_pids = loop {
        let p = child_pids(sup_pid);
        if p.len() == 2 {
            break p;
        }
        assert!(start.elapsed() < Duration::from_secs(15));
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    // And: 后台连续请求探针
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let probe_client = client.clone();
    let probe = tokio::spawn(async move {
        let mut dropped = 0usize;
        while !*stop_rx.borrow() {
            match probe_client.get(&url).send().await {
                Ok(r) if r.status().is_success() => {}
                _ => dropped += 1,
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        dropped
    });

    // When: 修改 config.yaml 后触发 _system/config?force=1 滚动换代
    write_yaml_config(&tmp.0, port, 2, "v2", &api_root, &tmp.0.join("app.db")).unwrap();
    let resp = client
        .post(format!(
            "http://127.0.0.1:{port}/v1/api/_system/config?force=1"
        ))
        .body("")
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        200,
        "rollout failed: {:?}",
        resp.text().await
    );

    // Then: 滚动期间零丢请求，新 worker 全部生效 v2
    let start = Instant::now();
    loop {
        let now_pids = child_pids(sup_pid);
        if now_pids.len() == 2 && now_pids.iter().all(|p| !old_pids.contains(p)) {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "slots did not roll"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let body = wait_http(port, Duration::from_secs(5)).await;
    assert_eq!(body["data"]["mark"], "v2");
    stop_tx.send(true).unwrap();
    assert_eq!(
        probe.await.unwrap(),
        0,
        "requests dropped during rolling handoff"
    );
}

// —— force-rollout 计划 Task 3：release 装模块 → reload 即换代 ——

fn write_release_src(src_root: &Path, version: &str, mark: &str) {
    let m = src_root.join("ping");
    std::fs::create_dir_all(&m).unwrap();
    std::fs::write(
        m.join("manifest.yaml"),
        format!("name: ping\ndesc: test module\nversion: {version}\n"),
    )
    .unwrap();
    std::fs::write(
        m.join("api.ts"),
        format!("function get() {{ json.ok({{ mark: '{mark}' }}); }}\nexport default {{ get }};\n"),
    )
    .unwrap();
}

fn run_build(src: &Path, dist: &Path) {
    let st = Command::new(env!("CARGO_BIN_EXE_oj"))
        .arg("build")
        .arg("-d")
        .arg(src)
        .arg("-o")
        .arg(dist)
        .status()
        .expect("run oj build");
    assert!(st.success(), "oj build failed");
}

async fn post_reload(port: u16, force: bool) -> (u16, serde_json::Value) {
    let url = format!("http://127.0.0.1:{port}/v1/api/_system/config");
    if force {
        let resp = reqwest::Client::new()
            .post(format!("{url}?force=1"))
            .body("")
            .send()
            .await
            .unwrap();
        let st = resp.status().as_u16();
        (st, resp.json().await.unwrap())
    } else {
        let resp = reqwest::Client::new()
            .post(url)
            .body("")
            .send()
            .await
            .unwrap();
        let st = resp.status().as_u16();
        (st, resp.json().await.unwrap())
    }
}

fn applied_has(body: &serde_json::Value, entry: &str) -> bool {
    body["data"]["applied"]
        .as_array()
        .map(|a| a.iter().any(|x| x.as_str() == Some(entry)))
        .unwrap_or(false)
}

#[tokio::test(flavor = "current_thread")]
async fn given_release_dist_when_module_upgraded_then_force_reload_rolls_and_reports_applied() {
    // Given: release dist 树（oj build 产 manifests.yaml 锁）+ supervisor 2 worker
    let tmp = TmpDir::new("force-roll");
    let src = tmp.0.join("src");
    let dist = tmp.0.join("dist");
    write_release_src(&src, "0.1.0", "code-v1");
    run_build(&src, &dist);
    let port = free_port();
    write_yaml_config(&tmp.0, port, 2, "v1", &dist, &tmp.0.join("app.db")).unwrap();
    let mut child = Guard(
        Command::new(env!("CARGO_BIN_EXE_oj"))
            .arg("serve")
            .arg("-c")
            .arg(tmp.0.join("config.yaml"))
            .arg("--api-path")
            .arg(&dist)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let sup_pid = child.0.id();
    wait_initial_listening(&mut child.0);
    let url = format!("http://127.0.0.1:{port}/v1/api/ping/");
    assert_eq!(
        wait_http(port, Duration::from_secs(30)).await["data"]["mark"],
        "code-v1"
    );
    let start = Instant::now();
    let old_pids = loop {
        let p = child_pids(sup_pid);
        if p.len() == 2 {
            break p;
        }
        assert!(start.elapsed() < Duration::from_secs(15), "pids: {p:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    // 探针：滚动全程零丢请求。每请求新建连接（pool_max_idle_per_host(0)）：被排空
    // worker 退出时关闭空闲池化连接，与 10ms 复用竞态会把「连接被正常关闭」误计为
    // 丢请求——真空窗会连丢多个，此处仍严格（连接/响应任一失败即计丢）。
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let probe_client = reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap();
    let probe_url = url.clone();
    let probe = tokio::spawn(async move {
        let mut dropped = 0usize;
        while !*stop_rx.borrow() {
            match probe_client.get(&probe_url).send().await {
                Ok(r) if r.status().is_success() => {}
                _ => dropped += 1,
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        dropped
    });

    // When 1: 模块升 0.2.0（盘上 manifests 变、config 未动）→ force=1
    write_release_src(&src, "0.2.0", "code-v2");
    run_build(&src, &dist);
    let (st, body) = post_reload(port, true).await;
    assert_eq!(st, 200, "force reload: {body}");
    assert!(
        applied_has(&body, "+ping@0.2.0"),
        "applied missing +ping@0.2.0: {}",
        body["data"]["applied"]
    );

    // Then 1: pid 全新、新代码生效、零丢
    let start = Instant::now();
    loop {
        let now_pids = child_pids(sup_pid);
        if now_pids.len() == 2 && now_pids.iter().all(|p| !old_pids.contains(p)) {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(40),
            "slots did not roll"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        wait_http(port, Duration::from_secs(10)).await["data"]["mark"],
        "code-v2"
    );

    // When 2（验收 5）: 升 0.3.0 → 不带 force 也判 changed（锁 diff 生效）
    write_release_src(&src, "0.3.0", "code-v3");
    run_build(&src, &dist);
    let (st, body) = post_reload(port, false).await;
    assert_eq!(st, 200, "non-force reload: {body}");
    assert!(
        applied_has(&body, "+ping@0.3.0"),
        "applied missing +ping@0.3.0: {}",
        body["data"]["applied"]
    );
    let start = Instant::now();
    let pids_after_v3 = loop {
        let now_pids = child_pids(sup_pid);
        if now_pids.len() == 2 {
            break now_pids;
        }
        assert!(
            start.elapsed() < Duration::from_secs(40),
            "slots did not roll"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(
        wait_http(port, Duration::from_secs(10)).await["data"]["mark"],
        "code-v3"
    );

    // Then 2（验收 4 / Review Focus 4）: 无任何变更 + 非 force → unchanged、pid 不变
    let pids_before = child_pids(sup_pid);
    let (st, body) = post_reload(port, false).await;
    assert_eq!(st, 200, "idle reload: {body}");
    assert_eq!(body["msg"], "unchanged", "{body}");
    let pids_after = child_pids(sup_pid);
    let mut a = pids_before.clone();
    a.sort();
    let mut b = pids_after.clone();
    b.sort();
    assert_eq!(a, b, "unchanged reload must not roll workers");
    let _ = pids_after_v3;

    stop_tx.send(true).unwrap();
    assert_eq!(
        probe.await.unwrap(),
        0,
        "requests dropped during rolling handoff"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn given_broken_manifests_when_force_reload_then_pre_flight_400_and_no_roll() {
    // 验收 4a：manifests 解析失败 = release_locks 预检 fail-fast → 400、不换代、旧代码续服务
    let tmp = TmpDir::new("pre-flight");
    let src = tmp.0.join("src");
    let dist = tmp.0.join("dist");
    write_release_src(&src, "0.1.0", "code-v1");
    run_build(&src, &dist);
    let port = free_port();
    write_yaml_config(&tmp.0, port, 2, "v1", &dist, &tmp.0.join("app.db")).unwrap();
    let mut child = Guard(
        Command::new(env!("CARGO_BIN_EXE_oj"))
            .arg("serve")
            .arg("-c")
            .arg(tmp.0.join("config.yaml"))
            .arg("--api-path")
            .arg(&dist)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let sup_pid = child.0.id();
    wait_initial_listening(&mut child.0);
    assert_eq!(
        wait_http(port, Duration::from_secs(30)).await["data"]["mark"],
        "code-v1"
    );
    let start = Instant::now();
    let old_pids = loop {
        let p = child_pids(sup_pid);
        if p.len() == 2 {
            break p;
        }
        assert!(start.elapsed() < Duration::from_secs(15), "pids: {p:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    // 顶层序列 → load_lock 的 from_str::<BTreeMap> 类型错 = Err（预检可辨的坏锁）。
    // （注意不能用任意垃圾文本：能解析成 map 的「坏 YAML」会绕过预检、走装配失败
    // 回滚腿——那是 4b 的语义。）
    std::fs::write(dist.join("manifests.yaml"), "- broken: [\n").unwrap();
    let (st, _body) = post_reload(port, true).await;
    assert_eq!(st, 400, "broken manifests must be rejected pre-flight");

    // pid 不变（未换代）且旧代码续服务
    let start = Instant::now();
    loop {
        let p = child_pids(sup_pid);
        if p.len() == 2 {
            let mut a = old_pids.clone();
            a.sort();
            let mut b = p;
            b.sort();
            assert_eq!(a, b, "no roll expected on pre-flight rejection");
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        wait_http(port, Duration::from_secs(5)).await["data"]["mark"],
        "code-v1"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn given_module_dir_incomplete_when_force_reload_then_rollback_500_and_old_serves() {
    // 验收 4b：锁可解析但模块树不完整 → 换代启动、新 worker 装配失败 → 回滚旧代
    let tmp = TmpDir::new("rollback");
    let src = tmp.0.join("src");
    let dist = tmp.0.join("dist");
    write_release_src(&src, "0.1.0", "code-v1");
    run_build(&src, &dist);
    let port = free_port();
    write_yaml_config(&tmp.0, port, 2, "v1", &dist, &tmp.0.join("app.db")).unwrap();
    let mut child = Guard(
        Command::new(env!("CARGO_BIN_EXE_oj"))
            .arg("serve")
            .arg("-c")
            .arg(tmp.0.join("config.yaml"))
            .arg("--api-path")
            .arg(&dist)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let sup_pid = child.0.id();
    wait_initial_listening(&mut child.0);
    assert_eq!(
        wait_http(port, Duration::from_secs(30)).await["data"]["mark"],
        "code-v1"
    );
    let start = Instant::now();
    let old_pids = loop {
        let p = child_pids(sup_pid);
        if p.len() == 2 {
            break p;
        }
        assert!(start.elapsed() < Duration::from_secs(15), "pids: {p:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    // 升 0.2.0 后删除新版本 manifest.yaml：锁可解析（预检过）但装配 fail-fast
    write_release_src(&src, "0.2.0", "code-v2");
    run_build(&src, &dist);
    std::fs::remove_file(dist.join("ping-0.2.0").join("manifest.yaml")).unwrap();

    let (st, body) = post_reload(port, true).await;
    assert_eq!(st, 500, "assembly failure must roll back: {body}");

    // 旧 worker 全员恢复（pid 与 boot 集合一致），旧代码续服务
    let start = Instant::now();
    loop {
        let p = child_pids(sup_pid);
        if p.len() == 2 {
            let mut a = old_pids.clone();
            a.sort();
            let mut b = p;
            b.sort();
            assert_eq!(a, b, "old workers must be restored after rollback");
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(90),
            "slots did not settle: {:?}",
            child_pids(sup_pid)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        wait_http(port, Duration::from_secs(10)).await["data"]["mark"],
        "code-v1"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn given_dsn_mode_when_module_upgraded_then_force_reload_reports_applied() {
    // builder check #1 钉死：DSN 分支 candidate cfg 必须先 fold_cli_mounts 再解锁。
    // 夹具刻意让 doc 无 mounts（挂载只来自 CLI --api-path）：漏 fold 时
    // release_locks 解析出空挂载 → new_locks={} → applied 恒假报 "-ping@x"（假卸载）
    // 而非 "+ping@0.2.0" —— 本测试红。
    let tmp = TmpDir::new("dsn-fold");
    let src = tmp.0.join("src");
    let dist = tmp.0.join("dist");
    write_release_src(&src, "0.1.0", "code-v1");
    run_build(&src, &dist);
    let port = free_port();
    // DSN 站的 config.yaml：无 mounts 段（挂载仅 CLI 提供）
    let mut server = only_js::config::ServerCfg {
        host: "127.0.0.1".into(),
        port,
        reload_api: true,
        worker_processes: 2,
        pool_size: 2,
        ..Default::default()
    };
    let now = serve::test_support::now_secs();
    serve::test_support::write_cert_into(
        &mut server,
        &tmp.0,
        now.saturating_sub(3600),
        now + 86_400,
    );
    let yaml = format!(
        "server:\n  host: 127.0.0.1\n  port: {port}\n  reload_api: true\n  worker_processes: 2\n  pool_size: 2\n  timeout: 30s\n  max_upload_bytes: 1048576\n  logs_max_m: 10\n  logs_keep_files: 2\n  public_key_path: {}\n  certificate_path: {}\ndb:\n  default: {}\nvars:\n  MARK: v1\n",
        server.public_key_path,
        server.certificate_path,
        oj_plugin_ffi::path_util::sqlite_file_dsn(&tmp.0.join("app.db"))
    );
    std::fs::write(tmp.0.join("config.yaml"), yaml).unwrap();
    let child = Guard(
        Command::new(env!("CARGO_BIN_EXE_oj"))
            .arg("serve")
            .arg("-c")
            .arg(format!("sqlite://{}", tmp.0.join("cfg.db").display()))
            .arg("--api-path")
            .arg(&dist)
            .env("OJ_CONFIG_DIR", &tmp.0)
            .spawn()
            .unwrap(),
    );
    let sup_pid = child.0.id();
    assert_eq!(
        wait_http(port, Duration::from_secs(30)).await["data"]["mark"],
        "code-v1"
    );
    let start = Instant::now();
    let old_pids = loop {
        let p = child_pids(sup_pid);
        if p.len() == 2 {
            break p;
        }
        assert!(start.elapsed() < Duration::from_secs(15), "pids: {p:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    // When: 模块升 0.2.0 → force=1
    write_release_src(&src, "0.2.0", "code-v2");
    run_build(&src, &dist);
    let (st, body) = post_reload(port, true).await;
    assert_eq!(st, 200, "force reload: {body}");
    assert!(
        applied_has(&body, "+ping@0.2.0"),
        "applied missing +ping@0.2.0 (DSN fold broken?): {}",
        body["data"]["applied"]
    );

    // Then: pid 全新、新代码生效
    let start = Instant::now();
    loop {
        let now_pids = child_pids(sup_pid);
        if now_pids.len() == 2 && now_pids.iter().all(|p| !old_pids.contains(p)) {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(40),
            "slots did not roll"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        wait_http(port, Duration::from_secs(10)).await["data"]["mark"],
        "code-v2"
    );
}
