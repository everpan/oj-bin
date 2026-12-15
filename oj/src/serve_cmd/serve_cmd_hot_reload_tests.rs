use super::hot_reload::{diff_configs, doc_sha};
use serde_yaml::Value;

/// 构造一个最小归一 raw 文档（各段给占位值，便于单点改写比对）。
fn base_doc() -> Value {
    serde_yaml::from_str(
        r#"
server: { host: "0.0.0.0", port: 9778 }
mounts:
  - { prefix: "/v1/api", api: "./src" }
db: { default: "sqlite://./a.db" }
redis: { default: "redis://localhost" }
vars: { FOO: "bar" }
"#,
    )
    .unwrap()
}

#[test]
fn diff_classifies_restart_pending() {
    let old = base_doc();
    let mut new = base_doc();
    // 改 db → 后端段：restart_pending（沿用旧池，重启后生效）。
    new["db"] = serde_yaml::from_str(r#"{ default: "sqlite://./b.db" }"#).unwrap();
    let (applied, restart_pending, kept) = diff_configs(&old, &new);
    assert!(restart_pending.contains(&"db".to_string()));
    assert!(!applied.contains(&"db".to_string()));
    assert!(!kept.contains(&"db".to_string()));
}

#[test]
fn diff_classifies_kept_listener() {
    let old = base_doc();
    let mut new = base_doc();
    // 改 server（port/host/证书）→ listener 级沿旧：kept_listener。
    new["server"] = serde_yaml::from_str(r#"{ host: "127.0.0.1", port: 9779 }"#).unwrap();
    let (_applied, restart_pending, kept) = diff_configs(&old, &new);
    assert!(kept.contains(&"server".to_string()));
    assert!(!restart_pending.contains(&"server".to_string()));
}

#[test]
fn diff_classifies_applied() {
    let old = base_doc();
    let mut new = base_doc();
    // 改 mounts（路由树）→ applied（本代生效；v0.1.122 D4 后 vars 等冻结段
    // 不再走 applied，见 diff_configs_frozen_sections_now_restart_pending）。
    new["mounts"] = serde_yaml::from_str(
        r#"
  - { prefix: "/v1/api", api: "./src" }
  - { prefix: "/v2/api", api: "./src2" }
"#,
    )
    .unwrap();
    let (applied, restart_pending, kept) = diff_configs(&old, &new);
    assert!(applied.contains(&"mounts".to_string()));
    assert!(!restart_pending.contains(&"mounts".to_string()));
    assert!(!kept.contains(&"mounts".to_string()));
}

/// 特权面段（ojm PR-3 安全阻塞项 3 修复，对抗单测）：platform / fs 段变更
/// 归 restart_pending——若随热更生效，特权模块可热改自己的 API/exec/fs
/// 白名单（自提权链）。HTTP 与 JS 回调共享此分类。
#[test]
fn diff_privilege_segments_never_hot_apply() {
    for key in ["platform", "fs"] {
        let old = base_doc();
        let mut new = base_doc();
        new[key] = serde_yaml::from_str(if key == "platform" {
            r#"{ modules: ["attacker"], root: "./p", trusted_paths: [] }"#
        } else {
            r#"{ root: "./elsewhere", readonly: false }"#
        })
        .unwrap();
        let (applied, restart_pending, kept) = diff_configs(&old, &new);
        assert!(
            restart_pending.contains(&key.to_string()),
            "{key} must be restart_pending: applied={applied:?} rp={restart_pending:?}"
        );
        assert!(
            !applied.contains(&key.to_string()),
            "{key} must not hot apply"
        );
        assert!(!kept.contains(&key.to_string()));
    }
}

#[test]
fn diff_unchanged_is_empty() {
    let old = base_doc();
    let new = base_doc();
    let (applied, restart_pending, kept) = diff_configs(&old, &new);
    assert!(applied.is_empty());
    assert!(restart_pending.is_empty());
    assert!(kept.is_empty());
}

#[test]
fn doc_sha_is_idempotent() {
    let a = base_doc();
    let b = base_doc();
    assert_eq!(doc_sha(&a).unwrap(), doc_sha(&b).unwrap());
}

#[test]
fn doc_sha_changes_on_edit() {
    let a = base_doc();
    let mut b = base_doc();
    b["vars"] = serde_yaml::from_str(r#"{ FOO: "changed" }"#).unwrap();
    assert_ne!(doc_sha(&a).unwrap(), doc_sha(&b).unwrap());
}

// ----- Task 4（v0.1.122）：锁检测 / applied 契约 / 冻结段归位 -----

use super::hot_reload::{lock_diff, locks_changed};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

fn lock(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(m, v)| (m.to_string(), v.to_string()))
        .collect()
}

/// B6 applied 契约：升级 = `-旧@v` + `+新@v`（先减后增）、新增 = `+`、卸载 = `-`，
/// 全量按模块名排序；无变化 = 空。
#[test]
fn lock_diff_add_remove_upgrade() {
    let old = lock(&[("a", "1.0.0"), ("c", "2.0.0")]);
    let new = lock(&[("a", "1.0.1"), ("b", "0.1.0")]);
    assert_eq!(
        lock_diff(&old, &new),
        vec![
            "-a@1.0.0".to_string(),
            "+a@1.0.1".to_string(),
            "+b@0.1.0".to_string(),
            "-c@2.0.0".to_string(),
        ]
    );
    assert!(lock_diff(&old, &old).is_empty());
}

/// B18 检测口径：同一条目跨挂载树移动（两锁文件互换）——merged map 无差但
/// per-file 有差，必须判「变」（否则装/卸空转）；文件键增删也算变。
#[test]
fn locks_changed_per_file_cross_mount_move() {
    let k1 = PathBuf::from("/d1/manifests.yaml");
    let k2 = PathBuf::from("/d2/manifests.yaml");
    let old = HashMap::from([(k1, lock(&[("a", "1.0.0")])), (k2, BTreeMap::new())]);
    let new = HashMap::from([
        (PathBuf::from("/d1/manifests.yaml"), BTreeMap::new()),
        (PathBuf::from("/d2/manifests.yaml"), lock(&[("a", "1.0.0")])),
    ]);
    assert!(locks_changed(&old, &new));
    assert!(!locks_changed(&old, &old));
    let shrunk = HashMap::from([(PathBuf::from("/d1/manifests.yaml"), lock(&[("a", "1.0.0")]))]);
    assert!(locks_changed(&old, &shrunk));
}

/// B19 后半：vars/oidc/db_query/db_trace/ws 冻结段改动 → restart_pending（不再误标 applied）。
#[test]
fn diff_configs_frozen_sections_now_restart_pending() {
    for key in [
        "vars", "oidc", "db_query", "db_trace", "ws", "work", "chrome",
    ] {
        let old = base_doc();
        let mut new = base_doc();
        new[key] = serde_yaml::from_str("x: 1").unwrap();
        let (applied, restart_pending, _kept) = diff_configs(&old, &new);
        assert!(
            restart_pending.contains(&key.to_string()),
            "{key} must be restart_pending"
        );
        assert!(
            !applied.contains(&key.to_string()),
            "{key} must not hot apply"
        );
    }
}

// ----- Task 5（v0.1.122）：ojInfo capabilities 广播 -----

use super::{Registries, assemble_ojinfo};

/// ojInfo build 段报 reload capabilities（安装器/运维据此判定热装/匿名口径/
/// cron 存活能力可用与否）。
#[test]
fn ojinfo_has_capabilities() {
    let cfg = super::Config::default();
    let info = assemble_ojinfo(
        &cfg,
        &serde_json::json!({}),
        &[],
        &Registries::default(),
        None,
    );
    assert_eq!(
        info.build["capabilities"],
        serde_json::json!([
            "reload.assemble_modules",
            "reload.anon_per_reload",
            "reload.cron_survives",
        ])
    );
}

// ----- Task 5（v0.1.150 P1a）：worker 面 reload 换代清扫 -----

use std::sync::Arc;
use std::time::{Duration as StdDuration, Instant as StdInstant};

use crate::app::ResourceProfiles;
use only_js::bridge::work_pool::{ErrorKind, PostError, WorkPayload};

/// deadline 有界轮询（仓库纪律：禁固定 sleep 当同步）。
fn poll_until(cond: impl Fn() -> bool, what: &'static str) {
    let deadline = StdInstant::now() + StdDuration::from_secs(10);
    while !cond() {
        assert!(StdInstant::now() < deadline, "timeout waiting: {what}");
        std::thread::sleep(StdDuration::from_millis(5));
    }
}

fn wp(v: serde_json::Value) -> WorkPayload {
    WorkPayload {
        json: v,
        bytes: None,
    }
}

/// do_reload 挂钩的端到端钉子：gen1 经装配 manager spawn 两个 worker（一忙一闲）
/// → do_reload（force）在「旧任务池收场后、swap 前」bump+sweep → 空闲者即时
/// terminate（此后 post 落 terminated）、忙者消息边界 retire（在途工单正常落定后
/// 自葬）→ 同 manager 新代 spawn 名额独立且往返可用。
#[tokio::test(flavor = "current_thread")]
async fn reload_sweeps_old_generation() {
    let base = std::env::temp_dir().join(format!("oj-reload-work-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    // 项目树：src 挂载（一个最小模块）+ 证书（from_config 证书门禁必配，复用
    // sample 示例证书——与既有 reload e2e 同源）。
    std::fs::create_dir_all(base.join("src/wmod")).unwrap();
    std::fs::write(
        base.join("src/wmod/manifest.yaml"),
        "name: wmod\ndesc: d\nversion: 0.1.0\n",
    )
    .unwrap();
    std::fs::write(
        base.join("src/wmod/api.js"),
        "export default { get: async () => json.ok(1) };",
    )
    .unwrap();
    std::fs::create_dir_all(base.join("config")).unwrap();
    for f in ["cert.jws", "public.pem"] {
        let src = concat!(env!("CARGO_MANIFEST_DIR"), "/../sample/config/");
        std::fs::copy(format!("{src}{f}"), base.join("config").join(f)).unwrap();
    }
    let cfg_path = base.join("config.yaml");
    std::fs::write(
        &cfg_path,
        "server:\n  host: \"127.0.0.1\"\n  port: 19787\n  public_key_path: \"config/public.pem\"\n  certificate_path: \"config/cert.jws\"\n  reload_api: true\nmounts:\n  - prefix: \"/v1/api\"\n    api: \"src\"\nwork:\n  max_workers: 4\n  budget_ms: 30000\n",
    )
    .unwrap();

    // gen1 装配（冷启动；槽位 None——本用例不触 reloadConfig）。
    let (cfg, top, config_dir) = super::load_cfg(Some(cfg_path.to_str().unwrap()), false).unwrap();
    let app = super::App::from_config(
        cfg,
        &top,
        &config_dir,
        false,
        &ResourceProfiles::default(),
        None,
        None,
        None,
    )
    .await
    .unwrap();
    let mgr = app
        .backend()
        .stable()
        .work
        .clone()
        .expect("serve 装配应注入 worker manager");
    assert_eq!(mgr.generation(), 1, "首代代数应为 1");

    // 忙者：350ms 自旋后回包（dispatch 跨 reload 在途）。
    let spin = base.join("spin.js");
    std::fs::write(
        &spin,
        "onmessage = async (e) => { const t0 = Date.now(); while (Date.now() - t0 < 350) { await 0; } postMessage({echo: e.message.x}); };",
    )
    .unwrap();
    let busy_w = mgr.spawn(&spin, None).expect("spawn busy worker");
    let inflight = mgr
        .post(busy_w, wp(serde_json::json!({ "x": 1 })), None)
        .expect("post inflight");
    poll_until(|| mgr.busy(busy_w), "busy dispatch in flight");
    // 闲者：reload 时空闲 → sweep 立即 terminate。
    let idle_w = mgr.spawn(&spin, None).expect("spawn idle worker");

    // ctx：与 serve_hot_reload_branch 同构（直接驱动真实 do_reload）。
    let doc: serde_yaml::Value =
        serde_yaml::from_slice(&std::fs::read(&cfg_path).unwrap()).unwrap();
    let sha = doc_sha(&doc).unwrap();
    let task_flag = Arc::new(tokio::sync::Mutex::new(Arc::new(
        std::sync::atomic::AtomicBool::new(false),
    )));
    let tasking = crate::tasks::assemble_tasking(
        &only_js::config::TasksCfg::default(),
        &base.join("src"),
        app.make_task_bridge(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
    )
    .unwrap();
    let ctx = Arc::new(super::hot_reload::HotReloadCtx {
        args: crate::args::ServeArgs {
            config: Some(cfg_path.to_string_lossy().into_owned()),
            ..Default::default()
        },
        top,
        config_dir: config_dir.clone(),
        base: "/v1/api".into(),
        dir: base.join("src"),
        profiles: ResourceProfiles::default(),
        backend: app.backend(),
        current_doc: tokio::sync::Mutex::new(doc),
        current_sha: tokio::sync::Mutex::new(sha),
        current_locks: tokio::sync::Mutex::new(HashMap::new()),
        config_path: cfg_path.clone(),
        tasking: tokio::sync::Mutex::new(tasking),
        current_task_flag: task_flag,
        committer: tokio::sync::OnceCell::new(),
        reload_slot: Arc::new(std::sync::OnceLock::new()),
        module_index: None,
    });
    let rs = serve::reload::ReloadState::new(
        Arc::new(app.router()),
        vec!["/v1/api".to_string()],
        app.auth_guard(),
        true,
        cfg_path.clone(),
        None,
        vec![],
    );
    ctx.set_committer(rs.committer());

    // do_reload（force）：旧任务池收场后、swap 前 bump+sweep。
    let exec = super::hot_reload::build_reload_executor(ctx.clone());
    let outcome = exec(true).map_err(|(_, e)| e).expect("do_reload ok");
    assert!(!outcome.unchanged);
    assert_eq!(mgr.generation(), 2, "换代后 manager 代数应 +1");

    // 闲者已被清扫：post 同步落 Dead(terminated)（deadline 轮询留收敛余量）。
    poll_until(
        || {
            matches!(
                mgr.post(idle_w, wp(serde_json::json!({ "x": 0 })), None),
                Err(PostError::Dead(ref e)) if e.kind == ErrorKind::Terminated
            )
        },
        "idle worker terminated by sweep",
    );
    // 忙者在途工单：消息边界正常落定（retire 语义——回包先于循环顶自葬）。
    let reply = tokio::time::timeout(StdDuration::from_secs(10), inflight.result())
        .await
        .expect("in-flight ticket settles within deadline")
        .expect("in-flight reply");
    assert_eq!(reply.json, serde_json::json!({ "echo": 1 }), "{reply:?}");
    // 忙者 dispatch 完成后于循环顶自葬：此后 post 落 terminated。
    poll_until(
        || {
            matches!(
                mgr.post(busy_w, wp(serde_json::json!({ "x": 0 })), None),
                Err(PostError::Dead(ref e)) if e.kind == ErrorKind::Terminated
            )
        },
        "retired busy worker dead after boundary",
    );

    // 新代 spawn 名额独立：旧代名额已归还，新 worker 记 gen2 且往返可用。
    let echo = base.join("echo.js");
    std::fs::write(
        &echo,
        "onmessage = (e) => { postMessage({ echo: e.message.x }); };",
    )
    .unwrap();
    let new_w = mgr.spawn(&echo, None).expect("spawn on new generation");
    let t2 = mgr
        .post(new_w, wp(serde_json::json!({ "x": 9 })), None)
        .expect("post new worker");
    let reply2 = tokio::time::timeout(StdDuration::from_secs(10), t2.result())
        .await
        .expect("new worker reply settles")
        .expect("reply ok");
    assert_eq!(reply2.json, serde_json::json!({ "echo": 9 }));
    mgr.shutdown_join();
    let _ = std::fs::remove_dir_all(&base);
}
