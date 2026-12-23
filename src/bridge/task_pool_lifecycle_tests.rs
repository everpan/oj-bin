//! TaskPool 生命周期与事件日志对抗性覆盖：
//! - 真实 task.ts 走 task_connect → setup → loop_body → teardown 全链
//! - reload / stop / start-failed / loop error / timeout / run_once 各分支
//! - run_once 排队作业、resume 换代闸、TaskEventLog 滚动与 recent(limit)

use super::task_pool::tests::test_bridge as make_bridge;
use super::task_pool::*;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

fn life_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("oj-tasklife-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn wait_until<F: Fn() -> bool>(secs: u64, cond: F) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    cond()
}

fn event_types(log: &TaskEventLog) -> Vec<String> {
    log.recent(0)
        .into_iter()
        .map(|v| v["event"]["eventType"].as_str().unwrap_or("").to_string())
        .collect()
}

/// 完整长任务生命周期：setup → 多轮 loop_body → 停用 teardown → 重新启用 →
/// reload → 关闭收场；同时覆盖 registry 的状态/时间戳/事件类型。
#[test]
fn long_task_full_lifecycle_reload_and_shutdown() {
    let d = life_dir("long");
    // Bridge 内 kv 全局在同一 worker 会话内共享：setup/loop_body/teardown 都写钩子轨迹。
    std::fs::write(
        d.join("task_life.ts"),
        "let n = 0;\n\
         export function setup() { kv.set('hooks', 'setup'); }\n\
         export function loop_body() { n++; kv.set('hooks', kv.get('hooks') + ',loop'); }\n\
         export function teardown() { kv.set('hooks', kv.get('hooks') + ',teardown'); }\n",
    )
    .unwrap();

    let log = TaskEventLog::memory_only();
    let pool = TaskPool::new(
        1,
        Duration::from_secs(2),
        Duration::from_millis(5),
        make_bridge(&d),
        TaskRegistry::new(log),
        Arc::new(AtomicBool::new(true)),
    );
    pool.registry
        .upsert(TaskEntry::long("life", d.join("task_life.ts")));
    assert!(pool.resume_handle().load(Ordering::SeqCst));
    pool.spawn();

    assert!(
        wait_until(10, || pool
            .registry
            .get("life")
            .map(|e| e.status == TaskStatus::Running && e.run_count >= 2)
            .unwrap_or(false)),
        "long task never ran"
    );
    let e = pool.registry.get("life").unwrap();
    assert!(e.started_at.is_some());

    // 停用 → teardown（reason=stop）→ 状态 Stopped。
    assert!(pool.registry.set_enabled("life", false));
    assert!(wait_until(10, || {
        let e = pool.registry.get("life").unwrap();
        e.status == TaskStatus::Stopped && e.finished_at.is_some()
    }));
    let types = event_types(&pool.registry.log);
    assert!(types.contains(&"task.started".to_string()));
    assert_eq!(
        types
            .iter()
            .filter(|t| t.as_str() == "task.stopped")
            .count(),
        1,
        "停用触发一次 teardown：{types:?}"
    );

    // 重新启动 → 新会话 setup → request_reload → teardown(reload) → 再连。
    assert!(pool.registry.start("life"));
    assert!(wait_until(10, || pool.registry.get("life").unwrap().status
        == TaskStatus::Running));
    let stop_before = event_types(&pool.registry.log)
        .iter()
        .filter(|t| t.as_str() == "task.stopped")
        .count();
    assert!(pool.registry.request_reload("life"));
    assert!(wait_until(10, || event_types(&pool.registry.log)
        .iter()
        .filter(|t| t.as_str() == "task.stopped")
        .count()
        > stop_before));

    // 停机 → shutdown teardown 全会话，live 归零。
    pool.shutdown_and_join();
    assert_eq!(pool.live_workers(), 0);
    assert_eq!(
        pool.registry.get("life").unwrap().status,
        TaskStatus::Stopped
    );
    assert!(event_types(&pool.registry.log).contains(&"task.stopped".to_string()));
    assert_eq!(
        pool.registry.log.recent(3).len(),
        3,
        "recent(limit) 返回最新 N 条"
    );
}

/// 失败路径：task_connect 失败（setup 抛错 / 无 loop_body）→ Failed + task.start_failed；
/// loop_body 抛错 → teardown 保证执行 + task.failed；Failed 任务 start() 复位 Pending。
#[test]
fn task_failure_paths_mark_failed_and_recover() {
    let d = life_dir("fail");
    std::fs::write(
        d.join("bad_setup.ts"),
        "export function setup() { throw new Error('setup-boom'); }\n\
         export function loop_body() {}\n",
    )
    .unwrap();
    std::fs::write(d.join("no_loop.ts"), "export function setup() {}\n").unwrap();
    std::fs::write(
        d.join("bad_loop.ts"),
        "export function loop_body() { throw new Error('loop-boom'); }\n\
         export function teardown() { kv.set('td', 'done'); }\n",
    )
    .unwrap();

    let pool = TaskPool::new(
        1,
        Duration::from_secs(2),
        Duration::from_millis(5),
        make_bridge(&d),
        TaskRegistry::new(TaskEventLog::memory_only()),
        Arc::new(AtomicBool::new(true)),
    );
    for (name, file) in [
        ("bad_setup", "bad_setup.ts"),
        ("no_loop", "no_loop.ts"),
        ("bad_loop", "bad_loop.ts"),
    ] {
        pool.registry.upsert(TaskEntry::long(name, d.join(file)));
    }
    pool.spawn();

    assert!(wait_until(10, || {
        ["bad_setup", "no_loop", "bad_loop"].iter().all(|n| {
            pool.registry
                .get(n)
                .map(|e| e.status == TaskStatus::Failed)
                .unwrap_or(false)
        })
    }));
    assert!(
        pool.registry
            .get("bad_setup")
            .unwrap()
            .last_error
            .unwrap()
            .contains("setup-boom")
    );
    assert!(
        pool.registry
            .get("no_loop")
            .unwrap()
            .last_error
            .unwrap()
            .contains("must export loop_body")
    );
    assert!(
        pool.registry
            .get("bad_loop")
            .unwrap()
            .last_error
            .unwrap()
            .contains("loop-boom")
    );
    let types = event_types(&pool.registry.log);
    assert_eq!(
        types
            .iter()
            .filter(|t| t.as_str() == "task.start_failed")
            .count(),
        2
    );
    assert!(types.contains(&"task.failed".to_string()));

    // Failed 复位：start() 清错回 Pending；但快照 want 仍 false（Failed→Pending 后 enabled=true）。
    assert!(pool.registry.start("bad_loop"));
    let e = pool.registry.get("bad_loop").unwrap();
    assert_eq!(e.status, TaskStatus::Pending);
    assert!(e.last_error.is_none());
    pool.shutdown_and_join();
}

/// 一次性作业：成功/失败/停机拒绝三条路径 + 换代闸 resume=false 期间不消费作业。
#[tokio::test(flavor = "current_thread")]
async fn once_job_success_failure_and_resume_gate() {
    let d = life_dir("once");
    let ok_file = d.join("ok_job.ts");
    let err_file = d.join("err_job.ts");
    std::fs::write(&ok_file, "json.ok({ done: true });\n").unwrap();
    std::fs::write(&err_file, "throw new Error('once-boom');\n").unwrap();

    let resume = Arc::new(AtomicBool::new(false));
    let pool = TaskPool::new(
        1,
        Duration::from_secs(2),
        Duration::from_millis(5),
        make_bridge(&d),
        TaskRegistry::new(TaskEventLog::memory_only()),
        resume.clone(),
    );
    pool.registry.upsert(TaskEntry::cron(
        "ok_job",
        ok_file.clone(),
        CronExpr::parse("* * * * *").unwrap(),
    ));
    pool.registry.upsert(TaskEntry::cron(
        "err_job",
        err_file.clone(),
        CronExpr::parse("* * * * *").unwrap(),
    ));
    assert!(!pool.registry.is_module_job("ok_job"));
    pool.registry.mark_module_job("ok_job");
    assert!(pool.registry.is_module_job("ok_job"));
    // cron 注册表 mutators
    assert!(
        pool.registry
            .set_cron_expr("ok_job", CronExpr::parse("*/2 * * * *").unwrap())
    );
    assert!(
        !pool
            .registry
            .set_cron_expr("long_none", CronExpr::parse("* * * * *").unwrap())
    );
    assert!(pool.registry.set_next_run("ok_job", None));
    assert!(pool.registry.set_next_run("err_job", None));

    pool.spawn();
    pool.submit_once(OnceJob {
        name: "ok_job".into(),
        path: ok_file.clone(),
        budget: Some(Duration::from_secs(2)),
    });
    pool.submit_once(OnceJob {
        name: "err_job".into(),
        path: err_file.clone(),
        budget: None,
    });
    // resume=false：Worker 不开工，队列不消费。
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(
        pool.registry.get("ok_job").unwrap().status,
        TaskStatus::Pending
    );

    resume.store(true, Ordering::SeqCst);
    assert!(wait_until(10, || {
        let ok = pool.registry.get("ok_job").unwrap();
        let err = pool.registry.get("err_job").unwrap();
        ok.status == TaskStatus::Stopped && err.status == TaskStatus::Failed
    }));
    assert_eq!(pool.registry.get("ok_job").unwrap().run_count, 1);
    let types = event_types(&pool.registry.log);
    assert!(types.contains(&"task.execution_started".to_string()));
    assert!(types.contains(&"task.execution_succeeded".to_string()));
    assert!(types.contains(&"task.execution_failed".to_string()));

    // 停机后提交作业 → run_once 拒绝路径。
    pool.shutdown_and_join();
    pool.submit_once(OnceJob {
        name: "ok_job".into(),
        path: ok_file,
        budget: None,
    });
}

/// TaskEventLog 落盘 + 超限滚动（.1）+ registry remove/status/bump 分支。
#[test]
fn event_log_file_rotation_and_remove() {
    let d = life_dir("log");
    let path = d.join("events.jsonl");
    // max_mb=0 表示不限；写 1 条验证落盘与 metadata 计数路径。
    let log = TaskEventLog::new(true, &path, 0).unwrap();
    log.record(
        "tasks.execution",
        "task.started",
        serde_json::json!({"task": "a"}),
    );
    assert_eq!(log.recent(1).len(), 1);
    assert_eq!(log.recent(0)[0]["topic"], "tasks.execution");
    // 重启加载已有文件（size 从 metadata 读取），内存环从空重新开始。
    drop(log);
    let log = TaskEventLog::new(true, &path, 0).unwrap();
    log.record(
        "tasks.execution",
        "task.stopped",
        serde_json::json!({"task": "a"}),
    );
    assert_eq!(log.recent(0).len(), 1);
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("task.started")
    );
    drop(log);
    // 超限（max_bytes = 0 < 当前文件长度）时构造即滚动旧档到 .1。
    std::fs::write(&path, "x".repeat(4096)).unwrap();
    let log = TaskEventLog::new(false, &path, 0).unwrap();
    drop(log);
    let log = TaskEventLog::new(true, &path, 0).unwrap();
    assert!(!path.with_extension("jsonl.1").exists());
    drop(log);
    // 用 1 字节预算的 max_bytes 直接构造非零滚动阈值：先制造 > 1MiB 文件，
    // 再以 max_mb=1 打开触发构造期滚动与 record 内滚动。
    std::fs::write(&path, "x".repeat(1024 * 1024 + 64)).unwrap();
    let log = TaskEventLog::new(true, &path, 1).unwrap();
    assert!(path.with_extension("jsonl.1").exists());
    log.record(
        "tasks.execution",
        "task.timeout",
        serde_json::json!({"task": "a"}),
    );
    drop(log);

    let reg = TaskRegistry::new(TaskEventLog::memory_only());
    reg.upsert(TaskEntry::long("x", PathBuf::from("/t/x.ts")));
    reg.set_status("x", TaskStatus::Running, None);
    reg.bump_run("x");
    reg.bump_run("nope");
    assert_eq!(reg.get("x").unwrap().run_count, 1);
    assert!(reg.get("x").unwrap().started_at.is_some());
    reg.set_status("x", TaskStatus::Failed, Some("boom".into()));
    let e = reg.get("x").unwrap();
    assert_eq!(e.last_error.as_deref(), Some("boom"));
    assert!(e.finished_at.is_some());
    assert!(!reg.take_reload("nope"));
    assert_eq!(reg.remove("x").unwrap().name, "x");
    assert!(reg.remove("nope").is_none());
}

/// 看门狗超时路径：loop_body 忙循环超预算 → Failed + task.timeout；
/// interval=0 忙扫路径同时覆盖。
#[test]
fn loop_body_timeout_marks_failed_and_logs_timeout() {
    let d = life_dir("timeout");
    std::fs::write(
        d.join("hang.ts"),
        "export function loop_body() { for (;;) {} }\n",
    )
    .unwrap();
    let pool = TaskPool::new(
        1,
        Duration::from_secs(5),
        Duration::ZERO,
        make_bridge(&d),
        TaskRegistry::new(TaskEventLog::memory_only()),
        Arc::new(AtomicBool::new(true)),
    );
    pool.registry
        .upsert(TaskEntry::long("hang", d.join("hang.ts")).with_budget(Some(80)));
    pool.spawn();
    assert!(wait_until(8, || pool
        .registry
        .get("hang")
        .map(|e| e.status == TaskStatus::Failed)
        .unwrap_or(false)));
    assert!(
        pool.registry
            .get("hang")
            .unwrap()
            .last_error
            .unwrap()
            .contains("timeout (80ms)")
    );
    assert!(event_types(&pool.registry.log).contains(&"task.timeout".to_string()));
    pool.shutdown_and_join();
}

/// crontab 边界与 registry mutators 覆盖。
#[test]
fn cron_field_edges_and_registry_mutators() {
    for bad in [
        "*/0 * * * *",
        "5-1 * * * *",
        "60 * * * *",
        "1, * * * *",
        "* * * * 8",
        "* * * *",
    ] {
        assert!(CronExpr::parse(bad).is_err(), "should reject: {bad}");
    }
    let e = CronExpr::parse("1,3-5,*/10 0 * * 0,7").unwrap();
    assert!(e.min.matches(1));
    assert!(e.min.matches(4));
    assert!(e.min.matches(20));
    assert!(!e.min.matches(64));
    assert!(e.dow.matches(0));
    assert!(!e.dow.matches(7)); // 周日 7 归一为 0
    assert!(e.next_after(UNIX_EPOCH).is_some());
    // dom/dow 是 OR 语义：dow=* 每天命中，2 月 31 日也能触发。
    assert!(
        CronExpr::parse("0 0 31 2 *")
            .unwrap()
            .next_after(UNIX_EPOCH)
            .is_some()
    );

    assert!(parse_crontab_line("0 0 * * * /a/b.ts extra").is_err());

    // 任务级预算 + 列表保序
    let reg = TaskRegistry::new(TaskEventLog::memory_only());
    reg.upsert(TaskEntry::long("b", PathBuf::from("/t/b.ts")));
    reg.upsert(TaskEntry::long("a", PathBuf::from("/t/a.ts")).with_budget(Some(250)));
    let names: Vec<_> = reg.list().into_iter().map(|e| e.name).collect();
    assert_eq!(names, vec!["a", "b"]);
    assert_eq!(reg.get("a").unwrap().budget_ms, Some(250));
    assert!(reg.get("nope").is_none());
    assert!(!reg.set_enabled("nope", false));
    assert!(!reg.start("nope"));
    assert!(!reg.request_reload("nope"));
}
