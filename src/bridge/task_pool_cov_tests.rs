use super::*;

#[test]
fn cron_field_and_crontab_error_and_edge_arms() {
    assert!(
        Field::parse("*/x", 0, 59, false)
            .unwrap_err()
            .contains("bad step")
    );
    assert!(
        Field::parse("*/0", 0, 59, false)
            .unwrap_err()
            .contains("step 0")
    );
    assert!(
        Field::parse("x-5", 0, 59, false)
            .unwrap_err()
            .contains("bad range")
    );
    assert!(
        Field::parse("1-x", 0, 59, false)
            .unwrap_err()
            .contains("bad range")
    );
    assert!(
        Field::parse("5-2", 0, 59, false)
            .unwrap_err()
            .contains("out of range")
    );
    assert!(
        Field::parse("70", 0, 59, false)
            .unwrap_err()
            .contains("out of range")
    );
    assert!(Field::parse("5-7", 0, 7, true).is_err());
    let dow = Field::parse("7-7,0", 0, 7, true).unwrap();
    assert!(dow.matches(0) && !dow.matches(7));
    let f = Field::parse("1-10/3", 0, 59, false).unwrap();
    assert!(f.matches(1) && f.matches(4) && f.matches(10) && !f.matches(2));
    assert!(!f.matches(99));

    assert!(CronExpr::parse("1 2 3 4").is_err());
    assert!(CronExpr::parse("@daily * * * *").is_err());
    assert!(CronExpr::parse("* 25 * * *").is_err());
    assert!(CronExpr::parse("* * 0 * *").is_err());
    assert!(CronExpr::parse("* * * 13 *").is_err());

    let every = CronExpr::parse("* * * * *").unwrap();
    assert!(
        every
            .next_after(UNIX_EPOCH - Duration::from_secs(120))
            .is_none()
    );
    let never = CronExpr {
        min: Field { bits: 1u64 << 63 },
        ..every.clone()
    };
    assert!(never.next_after(UNIX_EPOCH).is_none());
    let leap = CronExpr::parse("0 0 29 2 *").unwrap();
    assert!(leap.next_after(UNIX_EPOCH).is_some());

    assert!(parse_crontab_line("").is_err());
    assert!(parse_crontab_line("# only comment").is_err());
    assert!(parse_crontab_line("1 2 3").is_err());
    assert!(parse_crontab_line("1 2 3 4 5").is_err());
    assert!(parse_crontab_line("1 2 3 4 5 a.js extra").is_err());
    assert!(parse_crontab_line("bad 2 3 4 5 a.js").is_err());
    let (expr, path) = parse_crontab_line("*/5 * * * * tasks/a.js # trailing").unwrap();
    assert_eq!(path, "tasks/a.js");
    assert!(expr.min.matches(5));
}

#[test]
fn task_event_log_file_rotation_recent_cap_and_ring() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sub").join("events.jsonl");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let filler = vec![b'x'; 1_200_000];
    std::fs::write(&path, &filler).unwrap();
    // startup size > max_mb*MiB -> rename to .1
    let log = TaskEventLog::new(true, &path, 1).unwrap();
    let rolled1 = path.with_extension("jsonl.1");
    assert!(rolled1.exists());
    assert_eq!(std::fs::metadata(&rolled1).unwrap().len(), 1_200_000);

    let big = "y".repeat(400 * 1024);
    for i in 0..4 {
        log.record("t", "exec", serde_json::json!({"i": i, "pad": big}));
    }
    // 4th write triggers size > max_bytes rotation branch
    assert!(std::fs::metadata(&rolled1).unwrap().len() > 1_000_000);
    let cur_meta = std::fs::metadata(&path).unwrap();
    assert!(cur_meta.len() < 500 * 1024);
    assert_eq!(log.recent(2).len(), 2);
    assert_eq!(log.recent(0).len(), 4);

    let mem = TaskEventLog::memory_only();
    for i in 0..(RECENT_CAP + 5) {
        mem.record("t", "tick", serde_json::json!(i));
    }
    assert_eq!(mem.recent(0).len(), RECENT_CAP);
    assert_eq!(mem.recent(10).len(), 10);

    let nested = dir.path().join("a").join("b").join("c.jsonl");
    let _l2 = TaskEventLog::new(true, &nested, 0).unwrap();
    assert!(nested.exists());
}

#[test]
fn task_registry_full_state_machine_methods() {
    let reg = TaskRegistry::new(TaskEventLog::memory_only());
    reg.mark_module_job("a");
    assert!(reg.is_module_job("a") && !reg.is_module_job("b"));
    reg.upsert(TaskEntry::long("a", PathBuf::from("a.js")).with_budget(Some(500)));
    assert!(reg.get("a").is_some() && reg.get("zz").is_none());
    let snap = reg.snapshot("a").unwrap();
    assert!(snap.0 && snap.3 == Some(500));
    assert!(reg.snapshot("zz").is_none());
    assert_eq!(reg.list().len(), 1);
    assert!(reg.set_enabled("a", false));
    assert!(!reg.set_enabled("zz", true));
    assert!(!reg.snapshot("a").unwrap().0);

    reg.set_status("a", TaskStatus::Running, None);
    assert_eq!(reg.get("a").unwrap().status, TaskStatus::Running);
    reg.set_status("a", TaskStatus::Failed, Some("boom".into()));
    assert!(reg.get("a").unwrap().last_error.is_some());
    assert!(!reg.snapshot("a").unwrap().0);
    assert!(reg.start("a"));
    assert_eq!(reg.get("a").unwrap().status, TaskStatus::Pending);
    assert!(reg.get("a").unwrap().last_error.is_none());
    assert!(!reg.start("zz"));
    reg.set_status("a", TaskStatus::Stopped, None);
    reg.set_status("a", TaskStatus::Pending, None);
    assert!(reg.get("a").unwrap().finished_at.is_some());
    reg.bump_run("a");
    reg.bump_run("zz");
    assert_eq!(reg.get("a").unwrap().run_count, 1);

    assert!(!reg.set_cron_expr("a", CronExpr::parse("* * * * *").unwrap()));
    let cexpr = CronExpr::parse("*/5 * * * *").unwrap();
    reg.upsert(TaskEntry::cron("c", PathBuf::from("c.js"), cexpr));
    assert!(reg.set_cron_expr("c", CronExpr::parse("0 1 * * *").unwrap()));
    assert!(!reg.set_cron_expr("zz", CronExpr::parse("* * * * *").unwrap()));
    assert!(reg.request_reload("c"));
    assert!(reg.take_reload("c"));
    assert!(!reg.take_reload("c"));
    assert!(!reg.request_reload("zz"));
    assert!(!reg.take_reload("zz"));
    assert!(reg.set_next_run("c", None));
    assert!(!reg.set_next_run("zz", None));
    assert!(reg.remove("c").is_some());
    assert!(reg.remove("c").is_none());
}
