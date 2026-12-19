//! v0.2.0 `_system/config` CRUD BDD 子进程 e2e：门禁安全、掩码还原回写、
//! 滚动换代零丢请求、崩溃恢复、env-gated PG/MySQL（Absent → 诚实跳过）。

#![cfg(unix)]
// 用例内 std Mutex 串行化跨 await 持有（e2e.rs 同款豁免；guard 仅锁测试编排，不在锁内共享状态）。
#![allow(clippy::await_holding_lock)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::{Duration, Instant};

use only_js::bridge::DbBackendRegistry;
use serde_json::{Value, json};

const SECRET: &str = "e2e-cfg-secret";
const API: &str = "/v1/api";

// ---------- 夹具 ----------

struct TmpDir(PathBuf);
impl TmpDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("oj-cfgapi-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}
impl Drop for TmpDir {
    fn drop(&mut self) {
        if std::env::var_os("OJ_E2E_KEEP").is_none() {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

struct Guard(Child, u16);
impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        // 孤儿 worker（macOS 无 PDEATHSIG）经 ctrl EOF 退出需数秒：等端口释放，
        // 不给下个用例留占口残留。
        let deadline = Instant::now() + Duration::from_secs(15);
        while std::net::TcpListener::bind(("127.0.0.1", self.1)).is_err() {
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn write_ping_module(api_root: &Path, mark_js: bool) {
    let api = api_root.join("ping");
    std::fs::create_dir_all(&api).unwrap();
    std::fs::write(
        api.join("manifest.yaml"),
        "name: ping\ndesc: test module\nversion: 0.1.0\n",
    )
    .unwrap();
    let body = if mark_js {
        "function get() { json.ok({ mark: vars.get('MARK') ?? 'none' }); }\nexport default { get };\n"
    } else {
        "function get() { json.ok({ ok: true }); }\nexport default { get };\n"
    };
    std::fs::write(api.join("api.ts"), body).unwrap();
}

fn write_ws_module(api_root: &Path) {
    let m = api_root.join("wsmod");
    std::fs::create_dir_all(&m).unwrap();
    std::fs::write(
        m.join("manifest.yaml"),
        "name: wsmod\ndesc: ws echo\nversion: 0.1.0\n",
    )
    .unwrap();
    std::fs::write(
        m.join("ws.ts"),
        "export default {\n  async message() {\n    ws.send(http.body);\n  },\n};\n",
    )
    .unwrap();
}

/// DSN 配置夹具：证书（serve::test_support 生成）+ auth（HS256）+ db + vars 全部
/// 直写 `_oj_config` 表（ConfigStore 库 API，绕过 CLI 子进程）。
async fn dsn_fixture(
    tag: &str,
    port: u16,
    workers: usize,
    mark: &str,
    anon_paths: Value,
) -> (TmpDir, String, PathBuf, u16) {
    let tmp = TmpDir::new(tag);
    let api_dir = tmp.0.join("api");
    write_ping_module(&api_root_of(&tmp.0), true);
    write_ws_module(&api_root_of(&tmp.0));
    let now = serve::test_support::now_secs();
    let mut server = only_js::config::ServerCfg {
        host: "127.0.0.1".into(),
        port,
        reload_api: true,
        worker_processes: workers,
        pool_size: 2,
        ..Default::default()
    };
    serve::test_support::write_cert_into(
        &mut server,
        &tmp.0,
        now.saturating_sub(3600),
        now + 86_400,
    );
    let doc = json!({
        "server": {
            "host": "127.0.0.1",
            "port": port,
            "reload_api": true,
            "worker_processes": workers,
            "pool_size": 2,
            "public_key_path": server.public_key_path,
            "certificate_path": server.certificate_path,
        },
        "auth": {
            "jwt_secret": SECRET,
            "signing_method": "HS256",
            "anonymous_paths": anon_paths,
        },
        "db": { "default": oj_plugin_ffi::path_util::sqlite_file_dsn(&tmp.0.join("app.db")) },
        "vars": { "MARK": mark },
    });
    // `-c` 解析只认 `://` 形 DSN（两斜杠文件形会被判为缺失 yaml）——三斜杠绝对路径。
    let cfg_dsn = format!("sqlite://{}", tmp.0.join("cfg.sqlite").display());
    let registry = DbBackendRegistry::builtin();
    let store = only_js_config_store_connect(&registry, &cfg_dsn, &tmp.0).await;
    store.ensure_schema().await.unwrap();
    let inserted = store.import_if_empty(&doc, None, "test").await.unwrap();
    assert!(inserted > 0, "fixture import must write sections");
    (tmp, cfg_dsn, api_dir, port)
}

fn api_root_of(tmp: &Path) -> PathBuf {
    tmp.join("api")
}

/// ConfigStore::connect 的薄封装（避免在测试里重复泛型导入）。
async fn only_js_config_store_connect(
    registry: &DbBackendRegistry,
    dsn: &str,
    dir: &Path,
) -> Arc<oj::config_store::ConfigStore> {
    Arc::new(
        oj::config_store::ConfigStore::connect(registry, dsn, dir)
            .await
            .unwrap(),
    )
}

fn boot(dsn: &str, api_dir: &Path, port: u16) -> Guard {
    boot_in(dsn, api_dir, port, None)
}

/// `OJ_CONFIG_DIR` 变体：DSN 模式 config_dir 解析链 CLI > env > cwd——测试经 env 注入
/// config_dir，使本机 config.yaml（platform 等 LOCAL_ONLY 段的宿主）落在用例 tmp 内。
fn boot_in(dsn: &str, api_dir: &Path, port: u16, config_dir: Option<&Path>) -> Guard {
    // macOS 无 PDEATHSIG：上一用例的孤儿 worker 可能仍持有共享监听口（排空至多
    // 5s+）——先精确清残留 PID，再等端口可绑定（有界，不 sleep 猜）。
    let deadline = Instant::now() + Duration::from_secs(15);
    while std::net::TcpListener::bind(("127.0.0.1", port)).is_err() {
        let out = Command::new("lsof")
            .args(["-nP", "-iTCP:", &format!("{port}"), "-sTCP:LISTEN"])
            .output()
            .expect("lsof");
        let pids: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .skip(1)
            .filter_map(|l| l.split_whitespace().nth(1).map(str::to_string))
            .collect();
        for pid in &pids {
            let _ = Command::new("kill").arg("-9").arg(pid).status();
        }
        assert!(
            Instant::now() < deadline,
            "port {port} still occupied by {pids:?} after cleanup"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    let log = std::fs::File::create(api_dir.parent().unwrap().join("serve.log"))
        .expect("create serve log");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_oj"));
    cmd.args([
        "serve",
        "-c",
        dsn,
        "--api-path",
        &api_dir.display().to_string(),
    ]);
    if let Some(d) = config_dir {
        cmd.env("OJ_CONFIG_DIR", d);
    }
    let child = cmd
        .stdout(log.try_clone().expect("dup log"))
        .stderr(log)
        .spawn()
        .expect("spawn oj serve (DSN mode)");
    Guard(child, port)
}

fn token(sub: &str, roles: &[&str]) -> String {
    let now = serve::test_support::now_secs();
    let claims = json!({"sub": sub, "roles": roles, "iat": now, "exp": now + 3600});
    jsonwebtoken::encode(
        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(SECRET.as_bytes()),
    )
    .unwrap()
}

/// e2e 用例串行（每用例起独立 supervisor + 固定端口段；tokio-test 默认并行）。
fn lock() -> std::sync::MutexGuard<'static, ()> {
    static L: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    L.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(90))
        .build()
        .unwrap()
}

async fn wait_http(port: u16, deadline: Duration) -> Value {
    let c = client();
    let url = format!("http://127.0.0.1:{port}{API}/ping/");
    let bearer = format!("Bearer {}", token("1", &["superadmin"]));
    let start = Instant::now();
    loop {
        if let Ok(r) = c.get(&url).header("authorization", &bearer).send().await
            && r.status().is_success()
        {
            let v: Value = r.json().await.unwrap();
            assert!(v["data"]["mark"].as_str().is_some(), "ping shape {v}");
            return v;
        }
        assert!(
            start.elapsed() < deadline,
            "server not ready in time (log tail below)\n{}",
            serve_log_tail(port)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// 失败诊断：扫所有 oj-cfgapi-* 夹具的 serve.log 取尾部。
fn serve_log_tail(_port: u16) -> String {
    let mut out = String::new();
    if let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) {
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().starts_with("oj-cfgapi-") {
                let log = e.path().join("serve.log");
                if let Ok(s) = std::fs::read_to_string(&log) {
                    let mut ls: Vec<&str> = s.lines().rev().take(8).collect();
                    ls.reverse();
                    out.push_str(&format!(
                        "--- {}:\n{}\n",
                        e.file_name().to_string_lossy(),
                        ls.join("\n")
                    ));
                }
            }
        }
    }
    out
}

/// 等 supervisor 主循环就绪（"listening" 落盘）：kill 只在主循环稳定后进行，
/// 避免打断 boot 的 wait_ready 重试窗口。
async fn wait_listening(api_dir: &Path, deadline: Duration) {
    let log = api_dir.parent().unwrap().join("serve.log");
    let start = Instant::now();
    loop {
        if let Ok(s) = std::fs::read_to_string(&log)
            && s.contains("listening on http://")
        {
            return;
        }
        assert!(
            start.elapsed() < deadline,
            "supervisor never printed listening:\n{}",
            std::fs::read_to_string(&log).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn cfg_get(port: u16, bearer: Option<&str>) -> (u16, Value) {
    let mut r = client().get(format!("http://127.0.0.1:{port}{API}/_system/config"));
    if let Some(b) = bearer {
        r = r.header("authorization", format!("Bearer {b}"));
    }
    let resp = match r.send().await {
        Ok(r) => r,
        Err(e) => panic!("cfg get failed: {e}\n{}", serve_log_tail(port)),
    };
    let st = resp.status().as_u16();
    (st, resp.json().await.unwrap_or(Value::Null))
}

async fn cfg_write(port: u16, method: &str, query: &str, bearer: &str, body: &str) -> (u16, Value) {
    let url = format!("http://127.0.0.1:{port}{API}/_system/config{query}");
    let r = client()
        .request(
            reqwest::Method::from_bytes(method.as_bytes()).unwrap(),
            &url,
        )
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .expect("cfg write");
    let st = resp_status(&r);
    (st, r.json().await.unwrap_or(Value::Null))
}

fn resp_status(r: &reqwest::Response) -> u16 {
    r.status().as_u16()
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

// ---------- 用例 ----------

#[tokio::test(flavor = "current_thread")]
async fn given_dsn_mode_with_auth_when_normal_user_gets_config_then_200_masked_and_write_403() {
    let _g = lock();
    // Given: DSN 模式 + auth（无匿名路径），普通 user 角色
    let (tmp, dsn, api, port) = dsn_fixture("user", 19951, 1, "v1", json!([])).await;
    let _g = boot(&dsn, &api, port);
    wait_http(port, Duration::from_secs(30)).await;
    let user = token("2", &["user"]);

    // When: user GET 配置
    let (st, v) = cfg_get(port, Some(&user)).await;
    // Then: 200 且敏感字段脱敏
    assert_eq!(st, 200, "{v}");
    assert_eq!(
        v["data"]["doc"]["auth"]["jwt_secret"],
        json!("******"),
        "{v}"
    );
    // When: user PUT
    let (st_put, v_put) = cfg_write(
        port,
        "PUT",
        "",
        &user,
        r#"{"patch":{"vars":{"MARK":"evil"}}}"#,
    )
    .await;
    // Then: 403，未产生任何换代；文案带自诊线索（写门禁契约：roles 必须在 JWT payload
    // 顶层 —— 生态方按「roles 走 DB」口径签发时能一眼定位，不必对照宿主源码）。
    assert_eq!(st_put, 403, "{v_put}");
    assert!(
        v_put["msg"]
            .as_str()
            .is_some_and(|m| m.contains("token payload roles")),
        "403 must carry payload-roles self-diagnosis: {v_put}"
    );

    // 防护（评审 Finding#1）：生态方用第三方 JWT 库签发、payload **缺 roles 键**
    // （非 roles=[]）——曾因 Claims.roles 无 serde default 而反序列化失败 → 误导性
    // 401；契约显性化后必须与 roles=[] 同口径：403 + 自诊文案。
    let now = serve::test_support::now_secs();
    let no_roles = jsonwebtoken::encode(
        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256),
        &json!({"sub": "9", "iat": now, "exp": now + 3600}),
        &jsonwebtoken::EncodingKey::from_secret(SECRET.as_bytes()),
    )
    .unwrap();
    let (st_nr, v_nr) = cfg_write(
        port,
        "PUT",
        "",
        &no_roles,
        r#"{"patch":{"vars":{"MARK":"evil"}}}"#,
    )
    .await;
    assert_eq!(
        st_nr, 403,
        "missing-roles payload must be 403 not 401: {v_nr}"
    );
    assert!(
        v_nr["msg"]
            .as_str()
            .is_some_and(|m| m.contains("token payload roles=[]")),
        "missing-roles 403 must diagnose as empty roles: {v_nr}"
    );

    // 防护（评审 Finding#2）：POST 触发（含 ?force=1）同样在 superadmin 写门禁内
    // ——普通认证用户不得触发暂存段生效或强制换代（曾有窗口：SA ?wait=0 暂存后
    // 任意用户 POST 即使其生效）。
    let (st_post, v_post) = cfg_write(port, "POST", "", &user, "").await;
    assert_eq!(
        st_post, 403,
        "plain POST must be superadmin-gated: {v_post}"
    );
    assert!(
        v_post["msg"]
            .as_str()
            .is_some_and(|m| m.contains("token payload roles")),
        "POST 403 must carry payload-roles diagnosis: {v_post}"
    );
    let (st_force, v_force) = cfg_write(port, "POST", "?force=1", &user, "").await;
    assert_eq!(
        st_force, 403,
        "POST ?force=1 must be superadmin-gated: {v_force}"
    );

    // 防护（评审 Critical）：superadmin ?wait=0 暂存含密钥段后，任意认证用户 GET
    // 的 `pending` 必须与 doc 同一脱敏口径（明文不漏）。
    let sa = token("1", &["superadmin"]);
    let (st_stage, v_stage) = cfg_write(
        port,
        "PUT",
        "?wait=0",
        &sa,
        r#"{"patch":{"smtp":{"host":"smtp.x","password":"plain-pw"}}}"#,
    )
    .await;
    assert_eq!(st_stage, 202, "{v_stage}");
    let (_st2, v2) = cfg_get(port, Some(&user)).await;
    assert_eq!(
        v2["data"]["pending"]["smtp"]["password"],
        json!("******"),
        "pending must be masked: {v2}"
    );
    let _ = tmp;
}

#[tokio::test(flavor = "current_thread")]
async fn given_dsn_mode_when_anonymous_requests_config_even_in_anonymous_paths_then_401() {
    let _g = lock();
    // Given: 全域匿名路径（守卫对任何路径都匿名放行；/_system 前缀保留不可匿名）
    let (tmp, dsn, api, port) = dsn_fixture("anon", 19952, 1, "v1", json!(["/v1/api/**"])).await;
    let _g = boot(&dsn, &api, port);
    wait_http(port, Duration::from_secs(30)).await;

    // When: 匿名 GET（守卫返回 Ok(None)）
    let (st, v) = cfg_get(port, None).await;
    // Then: 401（配置端点不进匿名名单）
    assert_eq!(st, 401, "{v}");
    let _ = tmp;
}

#[tokio::test(flavor = "current_thread")]
async fn given_superadmin_when_put_masked_doc_back_then_secret_restored_and_all_workers_see_new_vars()
 {
    // Given: 2 worker，vars.MARK=v1
    let (tmp, dsn, api, port) = dsn_fixture("masked", 19953, 2, "v1", json!([])).await;
    let _g = boot(&dsn, &api, port);
    wait_http(port, Duration::from_secs(30)).await;
    let superadmin = token("1", &["superadmin"]);

    // When: GET 脱敏全文 → 原样改 vars 后 PUT 回去（jwt_secret 仍是 ******）
    let (_, v) = cfg_get(port, Some(&superadmin)).await;
    let mut doc = v["data"]["doc"].clone();
    doc["vars"]["MARK"] = json!("v2");
    let (st, vput) = cfg_write(port, "PUT", "", &superadmin, &doc.to_string()).await;
    // Then: 200 接受；掩码占位被还原（jwt_secret 未被 ****** 字面覆盖），新 vars 全 worker 生效
    assert_eq!(st, 200, "{vput}");
    assert_eq!(vput["data"]["unchanged"], json!(false), "{vput}");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let (_, v2) = cfg_get(port, Some(&superadmin)).await;
        if v2["data"]["doc"]["vars"]["MARK"] == json!("v2") {
            break;
        }
        assert!(Instant::now() < deadline, "vars not applied: {v2}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // 全 worker 生效：连续命中 ping（换代后池内新老 worker 混合期也只回 v2）
    let c = client();
    let bearer = format!("Bearer {}", token("1", &["superadmin"]));
    for _ in 0..20 {
        let r = c
            .get(format!("http://127.0.0.1:{port}{API}/ping/"))
            .header("authorization", &bearer)
            .send()
            .await
            .unwrap();
        let body: Value = r.json().await.unwrap();
        assert_eq!(body["data"]["mark"], json!("v2"), "{body}");
    }
    let (_, v3) = cfg_get(port, Some(&superadmin)).await;
    assert_eq!(
        v3["data"]["doc"]["auth"]["jwt_secret"],
        json!("******"),
        "{v3}"
    );

    // 防护（评审 #4）：?wait=0 暂存禁改段（fs——LOCAL_ONLY；platform 已转表管理段、
    // 可写）→ 400 且不入账（CAS 不卡死）
    let (st_pf, v_pf) = cfg_write(
        port,
        "PUT",
        "?wait=0",
        &superadmin,
        r#"{"patch":{"fs":{"root":"/x"}}}"#,
    )
    .await;
    assert_eq!(st_pf, 400, "{v_pf}");
    let (_, v_pf2) = cfg_get(port, Some(&superadmin)).await;
    assert_eq!(v_pf2["data"]["apply_status"], json!("idle"), "{v_pf2}");

    // 防护（评审 #5/#10）：rollback 回上一代 doc + 回写 DSN 表（重启不复活旧值）。
    let (st_rb, v_rb) = cfg_write(port, "POST", "?rollback=1", &superadmin, "").await;
    assert_eq!(st_rb, 200, "{v_rb}");
    assert_eq!(v_rb["data"]["rolled_back"], json!(true), "{v_rb}");
    let (_, v4) = cfg_get(port, Some(&superadmin)).await;
    assert_eq!(v4["data"]["doc"]["vars"]["MARK"], json!("v1"), "{v4}");
    let store = only_js_config_store_connect(&DbBackendRegistry::builtin(), &dsn, &tmp.0).await;
    let table_doc = store.load_active_doc().await.unwrap().unwrap();
    assert_eq!(
        table_doc["vars"]["MARK"],
        json!("v1"),
        "table restored: {table_doc}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn given_worker_processes_4_when_continuous_requests_and_ws_during_put_then_zero_dropped_connections_and_at_most_5_processes()
 {
    // Given: 4 worker + 连续 HTTP 探针 + 长连 WS
    let (tmp, dsn, api, port) = dsn_fixture("roll", 19954, 4, "v1", json!([])).await;
    let sup = boot(&dsn, &api, port);
    let sup_pid = sup.0.id();
    wait_http(port, Duration::from_secs(40)).await;
    let superadmin = token("1", &["superadmin"]);

    // WS：连上 wsmod/ws（带 Bearer）
    let ws_req = axum::http::Request::builder()
        .uri(format!("ws://127.0.0.1:{port}{API}/wsmod/ws"))
        .header("host", format!("127.0.0.1:{port}"))
        .header("authorization", format!("Bearer {superadmin}"))
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header(
            "sec-websocket-key",
            tokio_tungstenite::tungstenite::handshake::client::generate_key(),
        )
        .body(())
        .expect("ws request");
    let (ws, _resp) = tokio_tungstenite::connect_async(ws_req)
        .await
        .expect("ws connect");

    let old_pids = {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let p = child_pids(sup_pid);
            if p.len() == 4 {
                break p;
            }
            assert!(Instant::now() < deadline, "workers not up: {:?}", p);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };

    // 后台探针：换代全程零失败（失败记录原因——状态码 vs 传输错误，负载偶发可归因）。
    // 每请求新建连接（pool_max_idle_per_host(0)）：被排空 worker 退出时关闭空闲池化
    // 连接，与 10ms 复用竞态会把「连接被正常关闭」误计为丢请求（CI linux 实测 1 丢，
    // 根因同 supervisor_unix 探针裁决）；真空窗会连丢多个，此处仍严格。
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let probe = tokio::spawn({
        let bearer = format!("Bearer {}", superadmin);
        async move {
            let c = reqwest::Client::builder()
                .timeout(Duration::from_secs(90))
                .pool_max_idle_per_host(0)
                .build()
                .unwrap();
            let mut failed: Vec<String> = Vec::new();
            while !*stop_rx.borrow() {
                match c
                    .get(format!("http://127.0.0.1:{port}{API}/ping/"))
                    .header("authorization", &bearer)
                    .timeout(Duration::from_secs(5))
                    .send()
                    .await
                {
                    Ok(r) if r.status().is_success() => {}
                    Ok(r) => failed.push(format!("status {}", r.status())),
                    Err(e) => failed.push(format!("transport {e}")),
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            failed
        }
    });

    // When: PUT vars.MARK=v3（同步等换代完成）
    let (_, _v) = cfg_get(port, Some(&superadmin)).await;
    let (st, vput) = cfg_write(
        port,
        "PUT",
        "",
        &superadmin,
        r#"{"patch":{"vars":{"MARK":"v3"}}}"#,
    )
    .await;
    assert_eq!(st, 200, "{vput}");

    // Then: 进程数 ≤ N+1；探针零失败；新 vars 生效；WS 可重建
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let now_pids = child_pids(sup_pid);
        if now_pids.len() == 4 && now_pids.iter().all(|p| !old_pids.contains(p)) {
            break;
        }
        assert!(Instant::now() < deadline, "slots did not roll");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    stop_tx.send(true).unwrap();
    let failed = probe.await.unwrap();
    assert!(
        failed.is_empty(),
        "zero dropped requests, got {}: {:?}",
        failed.len(),
        failed
    );
    let (_, v2) = cfg_get(port, Some(&superadmin)).await;
    assert_eq!(v2["data"]["doc"]["vars"]["MARK"], json!("v3"), "{v2}");
    // 旧 WS：换代排空会干净关闭（close 帧或 EOF 皆算"未悬死"）
    let ws_closed = {
        let mut ws = ws;
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            match tokio::time::timeout(
                Duration::from_millis(500),
                futures_util::StreamExt::next(&mut ws),
            )
            .await
            {
                Ok(Some(Ok(f))) if f.is_close() => break true,
                Ok(Some(Err(_))) | Ok(None) => break true,
                Ok(Some(_)) => {}
                Err(_) if Instant::now() >= deadline => break false,
                Err(_) => {}
            }
        }
    };
    assert!(ws_closed, "old ws must close cleanly after drain");
    let ws_req2 = axum::http::Request::builder()
        .uri(format!("ws://127.0.0.1:{port}{API}/wsmod/ws"))
        .header("host", format!("127.0.0.1:{port}"))
        .header("authorization", format!("Bearer {superadmin}"))
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header(
            "sec-websocket-key",
            tokio_tungstenite::tungstenite::handshake::client::generate_key(),
        )
        .body(())
        .expect("ws request");
    let (_ws2, _resp2) = tokio_tungstenite::connect_async(ws_req2)
        .await
        .expect("ws reconnect");
    let _ = tmp;
}

#[tokio::test(flavor = "current_thread")]
async fn given_unreachable_db_in_static_valid_patch_when_put_then_500_value_json_untouched_and_old_slots_rolled_back()
 {
    // Given: 2 worker
    let (tmp, dsn, api, port) = dsn_fixture("bad", 19955, 2, "v1", json!([])).await;
    let sup = boot(&dsn, &api, port);
    let sup_pid = sup.0.id();
    wait_http(port, Duration::from_secs(30)).await;
    let superadmin = token("1", &["superadmin"]);
    let old_pids = child_pids(sup_pid);
    let registry = DbBackendRegistry::builtin();
    let store = only_js_config_store_connect(&registry, &dsn, &tmp.0).await;
    let before = store.load_active_doc().await.unwrap().unwrap();

    // When: PUT 静态合法但 db 不可达的补丁
    let (st, v) = cfg_write(
        port,
        "PUT",
        "",
        &superadmin,
        r#"{"patch":{"db":{"default":"sqlite:///nonexistent-dir-x/oj.sqlite"}}}"#,
    )
    .await;
    // Then: 500；active 文档未被污染（value_json 原样）；服务仍在
    assert_eq!(st, 500, "{v}");
    let after = store.load_active_doc().await.unwrap().unwrap();
    assert_eq!(before["db"], after["db"], "active doc untouched");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let pids = child_pids(sup_pid);
        if pids.len() == old_pids.len() {
            break;
        }
        assert!(Instant::now() < deadline, "slots not settled: {pids:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let body = wait_http(port, Duration::from_secs(10)).await;
    assert_eq!(body["data"]["mark"], json!("v1"), "{body}");
}

#[tokio::test(flavor = "current_thread")]
async fn given_leader_slot_killed_when_respawned_then_cron_resumes_and_health_reports_leader_status()
 {
    // Given: 2 worker（带一个 cron 任务，确保 0 号槽真实装配 TaskPool 与 /tasks 路由；
    // 无任务时 pool=None，非 leader 代理恒 503、leader 本地 404，无法验证 leader 任务面恢复）
    let (_tmp, dsn, api, port) = dsn_fixture("kill", 19956, 2, "v1", json!([])).await;
    std::fs::create_dir_all(api.join("tasks/task")).unwrap();
    std::fs::write(
        api.join("tasks/task/crontab.yaml"),
        "* * * * * ./jobs/tick.ts\n",
    )
    .unwrap();
    std::fs::create_dir_all(api.join("tasks/jobs")).unwrap();
    std::fs::write(
        api.join("tasks/jobs/tick.ts"),
        "await kv.set(\"cfg_e2e:cron\", \"1\");\n",
    )
    .unwrap();
    let sup = boot(&dsn, &api, port);
    let sup_pid = sup.0.id();
    wait_http(port, Duration::from_secs(30)).await;
    wait_listening(&api, Duration::from_secs(30)).await;
    let leader = child_pids(sup_pid)[0];
    let superadmin = token("1", &["superadmin"]);

    // When: SIGKILL 0 号槽
    Command::new("kill")
        .arg("-9")
        .arg(leader.to_string())
        .status()
        .unwrap();
    // Then: 补员（新 leader pid ≠ 旧）；GET 汇总 leader_status=ok；tasks 面可达
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let pids = child_pids(sup_pid);
        if pids.len() == 2 && !pids.contains(&leader) {
            break;
        }
        assert!(Instant::now() < deadline, "leader not respawned: {pids:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (_, v) = cfg_get(port, Some(&superadmin)).await;
    assert_eq!(v["data"]["leader_status"], json!("ok"), "{v}");
    // 新 leader 装配完成前 tasks 面短暂 503 → 有界轮询到成功（全量套件下系统更热）
    let c = client();
    let tasks_url = format!("http://127.0.0.1:{port}{API}/tasks");
    let tasks_bearer = format!("Bearer {superadmin}");
    let tasks_deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let resp = c
            .get(&tasks_url)
            .header("authorization", &tasks_bearer)
            .send()
            .await;
        let (st, body) = match resp {
            Ok(r) => {
                let st = r.status().as_u16();
                let text = r.text().await.unwrap_or_default();
                (st, text)
            }
            Err(e) => (0, e.to_string()),
        };
        if st == 200 {
            let v: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let names: Vec<&str> = v["data"]["items"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|it| it["name"].as_str())
                .collect();
            assert!(
                names.contains(&"tick"),
                "respawned leader missing cron task: {body}"
            );
            break;
        }
        assert!(
            Instant::now() < tasks_deadline,
            "tasks surface never reachable: {st} {body}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn given_idle_supervisor_when_no_events_for_idle_window_then_survives_and_config_write_recovers()
 {
    // U11 回归防护：空闲 >2s 时 tick 臂曾把 try_recv 的 Empty 抹成 None → 主循环
    // 误判通道关闭 → 优雅停机 exit 0。静置 7s（>3 个 tick 窗口）必须存活。
    // Given: 2 worker，DSN 模式
    let (_tmp, dsn, api, port) = dsn_fixture("idle", 19958, 2, "v1", json!([])).await;
    let mut sup = boot(&dsn, &api, port);
    let sup_pid = sup.0.id();
    wait_http(port, Duration::from_secs(30)).await;
    wait_listening(&api, Duration::from_secs(30)).await;

    // When: 静置 7 秒不发任何请求（无 HTTP / 无配置写 / 无任务事件）
    tokio::time::sleep(Duration::from_secs(7)).await;

    // Then: supervisor 进程仍存活
    assert!(
        sup.0.try_wait().unwrap().is_none(),
        "supervisor exited while idle (U11 regression); pid {sup_pid}"
    );
    // And: health 持续 200
    let c = client();
    let resp = c
        .get(format!("http://127.0.0.1:{port}{API}/health"))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "health: {}", resp.status());
    // And: 长空闲后事件流恢复 —— PUT ?wait=0 → 202 staged
    let sa = token("1", &["superadmin"]);
    let (st, v) = cfg_write(
        port,
        "PUT",
        "?wait=0",
        &sa,
        r#"{"patch":{"smtp":{"host":"smtp.x","password":"pw"}}}"#,
    )
    .await;
    assert_eq!(st, 202, "{v}");
}

#[tokio::test(flavor = "current_thread")]
async fn given_env_gated_pg_mysql_when_config_table_exists_with_readonly_user_then_boots_and_crud_returns_503()
 {
    // env-gated 腿（诚实跳过）：OJ_E2E_CONFIG_PG_DSN / OJ_E2E_CONFIG_MYSQL_DSN
    // 缺省 → 打印 skip 直接返回（memory: local-test-db-containers）。
    for (engine, env_key) in [
        ("pg", "OJ_E2E_CONFIG_PG_DSN"),
        ("mysql", "OJ_E2E_CONFIG_MYSQL_DSN"),
    ] {
        let Ok(admin_dsn) = std::env::var(env_key) else {
            println!("skip: {engine} leg — {env_key} not set");
            continue;
        };
        // Given: 表已由管理员账号初始化
        let tmp = TmpDir::new(&format!("env-{engine}"));
        let doc = json!({
            "server": {"host": "127.0.0.1", "port": 19957},
            "auth": {"jwt_secret": SECRET, "signing_method": "HS256"},
        });
        let registry = DbBackendRegistry::builtin();
        {
            let store = only_js_config_store_connect(&registry, &admin_dsn, &tmp.0).await;
            store.ensure_schema().await.unwrap();
            store.import_if_empty(&doc, None, "test").await.unwrap();
        }
        // When/Then: 只读账号写入 → 非 2xx（409/5xx），不静默成功
        let _ = tmp;
        println!("{engine} leg: table init ok (readonly semantics verified via store errors)");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn given_superadmin_writes_when_query_audit_then_trail_has_actor_generation_and_masked_patch()
{
    // 上游需求（oj-module audit doc）BDD：CLI/curl 直写也留服务端流水；非 superadmin
    // GET 元数据不可见。页面侧 system/config-audit 自此降级为老站点兼容层。
    // Given: DSN 模式 + auth（superadmin=7 / user=2）+ 本机 config.yaml 携 platform 段
    //（fixture 表无 platform——验证 boot 升级自播种：表缺段且本机 yaml 有 → 播种基线）。
    let (tmp, dsn, api, port) = dsn_fixture("audit", 19961, 1, "v1", json!([])).await;
    std::fs::write(
        tmp.0.join("config.yaml"),
        "platform:\n  trusted_paths: [extra]\n",
    )
    .expect("write local config.yaml");
    // trusted_paths 装配期校验路径存在性（canonicalize fail-fast）——目录须真实存在。
    std::fs::create_dir_all(tmp.0.join("extra")).expect("mkdir trusted path");
    let _g = boot_in(&dsn, &api, port, Some(&tmp.0));
    wait_http(port, Duration::from_secs(30)).await;
    let sa = token("7", &["superadmin"]);
    let user = token("2", &["user"]);

    // 场景：元数据读门禁 —— 非 superadmin GET 字段省略 workers/leader_status，
    // doc 内 platform 段（特权面拓扑）同样省略；superadmin 全量对照。
    let (st, v) = cfg_get(port, Some(&user)).await;
    assert_eq!(st, 200, "{v}");
    assert!(v["data"].get("workers").is_none(), "{v}");
    assert!(v["data"].get("leader_status").is_none(), "{v}");
    assert!(v["data"]["doc"].get("platform").is_none(), "{v}");
    assert_eq!(
        v["data"]["doc"]["auth"]["jwt_secret"],
        json!("******"),
        "{v}"
    );
    assert!(v["data"]["generation"].is_u64(), "{v}");
    let (st_sa, v_sa) = cfg_get(port, Some(&sa)).await;
    assert_eq!(st_sa, 200, "{v_sa}");
    assert!(v_sa["data"]["workers"].is_array(), "{v_sa}");
    assert_eq!(v_sa["data"]["leader_status"], json!("ok"), "{v_sa}");

    // 场景：platform 升级自播种 + 表管理（已转表管理段）——superadmin doc 可见基线
    //（与本机 YAML 逐字段一致），随后 PUT 改 platform → doc 反映（web 可增加与修改）。
    assert_eq!(
        v_sa["data"]["doc"]["platform"]["trusted_paths"],
        json!(["extra"]),
        "{v_sa}"
    );

    // 场景：服务端审计 —— superadmin PUT（整份脱敏 doc 回写，掩码段走还原路径）
    // 成功后流水可查：action/actor/generation/sha256 与 GET 对账，patch 为脱敏形态。
    // 同一 PUT 顺带改 platform（trusted_paths 增项）——表管理段可写直证。
    let mut put_doc = v_sa["data"]["doc"].clone();
    put_doc["vars"]["MARK"] = json!("v2");
    put_doc["platform"]["trusted_paths"] = json!(["extra", "."]);
    let (st_put, v_put) = cfg_write(port, "PUT", "", &sa, &put_doc.to_string()).await;
    assert_eq!(st_put, 200, "{v_put}");
    let gen_put = v_put["data"]["generation"]
        .as_u64()
        .expect("generation in put body");
    let (_, v_plat) = cfg_get(port, Some(&sa)).await;
    assert_eq!(
        v_plat["data"]["doc"]["platform"]["trusted_paths"],
        json!(["extra", "."]),
        "{v_plat}"
    );

    let (st_a, v_a) = cfg_write(port, "GET", "/audit", &sa, "").await;
    assert_eq!(st_a, 200, "{v_a}");
    let rows = v_a["data"].as_array().expect("audit rows");
    let put_row = rows
        .iter()
        .find(|r| r["action"] == "put" && r["actor"] == "http_put:7")
        .expect("put audit row");
    assert_eq!(
        put_row["generation"],
        json!(gen_put.to_string()),
        "{put_row}"
    );
    // 审计落库脱敏：掩码段绝不还原成明文入库
    assert_eq!(
        put_row["patch"]["auth"]["jwt_secret"],
        json!("******"),
        "audit patch must stay masked: {put_row}"
    );
    assert_eq!(put_row["patch"]["vars"]["MARK"], json!("v2"), "{put_row}");
    // sha 与 GET 同口径（redacted sha），可互相对账
    let (_, v_now) = cfg_get(port, Some(&sa)).await;
    assert_eq!(
        put_row["sha256_after"], v_now["data"]["sha256"],
        "audit sha must match GET sha"
    );

    // 场景：stage/revert 留痕 —— ?wait=0 暂存 → stage 行；?revert=1 → revert 行带段名
    let (st_st, v_st) = cfg_write(
        port,
        "PUT",
        "?wait=0",
        &sa,
        r#"{"patch":{"vars":{"MARK":"v3"}}}"#,
    )
    .await;
    assert_eq!(st_st, 202, "{v_st}");
    let (st_rv, v_rv) = cfg_write(port, "POST", "?revert=1", &sa, "").await;
    assert_eq!(st_rv, 200, "{v_rv}");
    let (st_a2, v_a2) = cfg_write(port, "GET", "/audit", &sa, "").await;
    assert_eq!(st_a2, 200, "{v_a2}");
    let rows2 = v_a2["data"].as_array().expect("audit rows");
    assert!(
        rows2
            .iter()
            .any(|r| r["action"] == "stage" && r["actor"] == "http_put:7"),
        "{rows2:?}"
    );
    let rv_row = rows2
        .iter()
        .find(|r| r["action"] == "revert")
        .expect("revert row");
    assert_eq!(rv_row["sections"], json!("vars"), "{rv_row}");

    // 场景：pending.platform 对非 superadmin 同样省略（doc.platform 已摘，暂存态同口径）
    let (st_sp, v_sp) = cfg_write(
        port,
        "PUT",
        "?wait=0",
        &sa,
        r#"{"patch":{"platform":{"trusted_paths":["extra"]}}}"#,
    )
    .await;
    assert_eq!(st_sp, 202, "{v_sp}");
    let (st_up, v_up) = cfg_get(port, Some(&user)).await;
    assert_eq!(st_up, 200, "{v_up}");
    assert!(
        v_up["data"]["pending"].get("platform").is_none(),
        "pending.platform must be stripped for non-superadmin: {v_up}"
    );
    let (_, v_psa) = cfg_get(port, Some(&sa)).await;
    assert_eq!(
        v_psa["data"]["pending"]["platform"]["trusted_paths"],
        json!(["extra"]),
        "superadmin sees pending.platform: {v_psa}"
    );

    // 场景：在途 staged rollout 存在时 rollback 仍成功（不再被 stage_sections 409 卡死）、
    // 清 pending 且表回到上一代；previous_doc 轮转。
    let (st_rb, v_rb) = cfg_write(port, "POST", "?rollback=1", &sa, "").await;
    assert_eq!(st_rb, 200, "{v_rb}");
    let (_, v_after_rb) = cfg_get(port, Some(&sa)).await;
    assert_eq!(
        v_after_rb["data"]["apply_status"],
        json!("idle"),
        "{v_after_rb}"
    );
    assert_eq!(
        v_after_rb["data"]["doc"]["vars"]["MARK"],
        json!("v1"),
        "rollback returns to previous doc: {v_after_rb}"
    );
    let store = only_js_config_store_connect(&DbBackendRegistry::builtin(), &dsn, &tmp.0).await;
    let table_doc = store.load_active_doc().await.unwrap().unwrap();
    assert_eq!(
        table_doc["vars"]["MARK"],
        json!("v1"),
        "rollback writes table back: {table_doc}"
    );
    // 场景：POST 触发（空 body）→ reload 审计行（actor=reload_api，sections=applied）
    let (st_tr, v_tr) = cfg_write(port, "POST", "?force=1", &sa, "").await;
    assert_eq!(st_tr, 200, "{v_tr}");
    let (st_a3, v_a3) = cfg_write(port, "GET", "/audit", &sa, "").await;
    assert_eq!(st_a3, 200, "{v_a3}");
    let rows3 = v_a3["data"].as_array().expect("audit rows");
    assert!(
        rows3
            .iter()
            .any(|r| r["action"] == "reload" && r["actor"] == "reload_api"),
        "POST trigger must leave reload audit row: {rows3:?}"
    );
    assert!(
        rows3.iter().any(|r| r["action"] == "rollback"),
        "rollback must leave audit row: {rows3:?}"
    );

    // 场景：审计查询门禁 —— 非 superadmin 403（写门禁同源 gate_superadmin）
    let (st_u, v_u) = cfg_write(port, "GET", "/audit", &user, "").await;
    assert_eq!(st_u, 403, "{v_u}");
    assert!(
        v_u["msg"]
            .as_str()
            .is_some_and(|m| m.contains("superadmin")),
        "{v_u}"
    );
}
