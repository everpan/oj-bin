//! REQ-CQ-01 / D2=A：DB 租约 + fencing + queue + 落盘审计的 BDD 单测。
//! 用 SQLite 内存库作信任根；断言「至多一次 + 可恢复」与 token 单调性。

use super::*;
use crate::bridge::SqlxAccessor;

async fn da() -> Arc<dyn DataAccessor> {
    SqlxAccessor::arc("sqlite::memory:")
        .await
        .expect("connect sqlite")
}

fn key(job: &str, tenant: &str, slot: &str) -> KeyArgs {
    KeyArgs {
        job: job.into(),
        tenant: tenant.into(),
        slot: slot.into(),
    }
}

fn acquire(job: &str, tenant: &str, slot: &str, owner: &str, overlap: &str) -> AcquireArgs {
    serde_json::from_value(json!({
        "job": job, "tenant": tenant, "slot": slot,
        "owner": owner, "overlap": overlap,
    }))
    .unwrap()
}

/// BDD：两实例并发抢同 (job,tenant,slot) → 至多一个 Won；另一个 SKIPPED，
/// 且 fencing token 单调（后者不会复用前者的号）。
#[tokio::test(flavor = "current_thread")]
async fn given_two_instances_when_acquire_same_slot_then_at_most_one_wins() {
    let db = da().await;
    let k = key("nightly", "t1", "round-1");
    let a = do_acquire(&db, &acquire("nightly", "t1", "round-1", "inst-A", "skip"))
        .await
        .unwrap();
    let b = do_acquire(&db, &acquire("nightly", "t1", "round-1", "inst-B", "skip"))
        .await
        .unwrap();
    let (af, bf) = match (a, b) {
        (Acquire::Won { fence: f1, .. }, Acquire::Skipped { fence: f2 }) => (f1, f2),
        other => panic!("期望一胜一跳，got {other:?}"),
    };
    assert!(af > 0 && bf > 0, "fence 必须是正整数 token");
    // SKIPPED 回传的是当前持有人的 fence（便于诊断），败方从未拿到独立令牌。
    assert_eq!(bf, af, "SKIPPED 应回传当前持有人 fence");
    assert!(check_fence_core(&db, &k, af).await.unwrap());
    assert!(
        !check_fence_core(&db, &k, af.saturating_add(9999))
            .await
            .unwrap()
    );
}

/// BDD：租约超时被另一实例接管 → 新 fence 更大；旧实例的过期 fence 在
/// check / renew / release 三处一律被拒（迟到写入打不进去）。
#[tokio::test(flavor = "current_thread")]
async fn given_expired_lease_when_taken_over_then_stale_fence_rejected() {
    let db = da().await;
    let k = key("report", "t2", "r1");
    let a = do_acquire(&db, &acquire("report", "t2", "r1", "inst-A", "skip"))
        .await
        .unwrap();
    let af = match a {
        Acquire::Won { fence, .. } => fence,
        other => panic!("first must win: {other:?}"),
    };
    // 模拟 A 崩溃 + 租约过期：把 lease_until 调到过去。
    let params: Vec<Value> = vec![json!("report"), json!("t2"), json!("r1")];
    db.exec_with_params(
        "update oj_job_lease set lease_until = 0 where job = ? and tenant = ? and slot = ?",
        &params,
    )
    .await
    .unwrap();
    assert!(
        !check_fence_core(&db, &k, af).await.unwrap(),
        "过期 fence 校验须失败"
    );
    assert!(
        !renew_core(&db, &k, af, 30_000).await.unwrap(),
        "过期 fence 续期须失败"
    );
    assert_eq!(
        release_core(&db, &k, af).await.unwrap(),
        Release::Stale,
        "过期 fence 释放须失败（不得误提升队列）"
    );

    // B 接管：拿到更大的 fence，校验/续期/释放都成功。
    let b = do_acquire(&db, &acquire("report", "t2", "r1", "inst-B", "skip"))
        .await
        .unwrap();
    let bf = match b {
        Acquire::Won { fence, .. } => fence,
        other => panic!("takeover must win: {other:?}"),
    };
    assert!(bf > af, "接管 fence 必须单调更大：{af} -> {bf}");
    assert!(check_fence_core(&db, &k, bf).await.unwrap());
    assert!(renew_core(&db, &k, bf, 30_000).await.unwrap());
    // 有效租约、队列空 → Done（释放成功），不得与 Stale 混淆。
    assert_eq!(release_core(&db, &k, bf).await.unwrap(), Release::Done);
}

/// BDD（overlap=queue）：首轮执行中第二轮触发 → 入队；首轮 release 后最老项被
/// 提升为新持有人（新 fence），实现串行化——不是并发双跑。
#[tokio::test(flavor = "current_thread")]
async fn given_overlap_queue_when_second_trigger_then_promoted_on_release() {
    let db = da().await;
    let k = key("nightly", "t3", "r1");
    let first = do_acquire(&db, &acquire("nightly", "t3", "r1", "inst-A", "queue"))
        .await
        .unwrap();
    let f1 = match first {
        Acquire::Won { fence, .. } => fence,
        other => panic!("first must win: {other:?}"),
    };
    let second = do_acquire(&db, &acquire("nightly", "t3", "r1", "inst-B", "queue"))
        .await
        .unwrap();
    match second {
        Acquire::Queued { depth } => assert_eq!(depth, 1),
        other => panic!("second must queue: {other:?}"),
    }
    // 排队期间 B 尚未持有租约：旧 fence 无效，A 仍有效。
    assert!(!check_fence_core(&db, &k, f1 + 1).await.unwrap());

    let Release::Promoted(owner, f2) = release_core(&db, &k, f1).await.unwrap() else {
        panic!("应提升排队项");
    };
    assert_eq!(owner, "inst-B");
    assert!(f2 > f1, "提升后的 fence 必须更大");
    assert!(
        check_fence_core(&db, &k, f2).await.unwrap(),
        "B 接管后 fence 有效"
    );

    // 评审回归：B 在 TTL 内轮询 acquire 必须领到 release 配发的同一 fence（不被覆盖），
    // 且第三方 C 在此期间只能排队、不得抢占 B 的租约。
    let claimed = do_acquire(&db, &acquire("nightly", "t3", "r1", "inst-B", "queue"))
        .await
        .unwrap();
    assert!(
        matches!(claimed, Acquire::Won { fence, .. } if fence == f2),
        "被提升方轮询 acquire 须领到同一 fence {f2}，got {claimed:?}"
    );
    let third = do_acquire(&db, &acquire("nightly", "t3", "r1", "inst-C", "queue"))
        .await
        .unwrap();
    assert!(
        matches!(third, Acquire::Queued { depth: 1 }),
        "B 持约期间 C 只能入队，got {third:?}"
    );
    let audit = audit_query_core(&db, "nightly", "t3", 100).await.unwrap();
    assert!(
        audit.iter().any(|r| r["event"] == "JOB_PROMOTED"),
        "提升须落 JOB_PROMOTED 审计: {audit:?}"
    );
}

/// BDD：租户隔离——不同 tenant 的同名 job 在同 slot 各自拿租约，互不阻塞。
#[tokio::test(flavor = "current_thread")]
async fn given_different_tenants_when_acquire_then_both_win() {
    let db = da().await;
    let a = do_acquire(&db, &acquire("bill", "tenant-A", "r1", "i1", "skip"))
        .await
        .unwrap();
    let b = do_acquire(&db, &acquire("bill", "tenant-B", "r1", "i2", "skip"))
        .await
        .unwrap();
    assert!(matches!(a, Acquire::Won { .. }));
    assert!(matches!(b, Acquire::Won { .. }));
}

/// BDD：审计落盘且可按 job/tenant 检索（重启后可定位失败）。
#[tokio::test(flavor = "current_thread")]
async fn given_audit_events_when_query_then_searchable_by_job_and_tenant() {
    let db = da().await;
    ensure_tables(&db).await.unwrap();
    emit_audit_raw(&db, "nightly", "t1", "s", "JOB_TRIGGERED", &json!({"n":1}))
        .await
        .unwrap();
    emit_audit_raw(&db, "nightly", "t2", "s", "JOB_SKIPPED", &json!({"n":2}))
        .await
        .unwrap();
    emit_audit_raw(&db, "weekly", "t1", "s", "JOB_DONE", &json!({"n":3}))
        .await
        .unwrap();

    let all = audit_query_core(&db, "", "", 100).await.unwrap();
    assert_eq!(all.len(), 3);
    let t1 = audit_query_core(&db, "nightly", "t1", 100).await.unwrap();
    assert_eq!(t1.len(), 1);
    assert_eq!(t1[0]["event"], "JOB_TRIGGERED");
    assert_eq!(t1[0]["detail"]["n"], 1);
    assert!(t1[0]["instance"].as_str().is_some_and(|s| !s.is_empty()));
    let nohit = audit_query_core(&db, "ghost", "", 100).await.unwrap();
    assert!(nohit.is_empty());
}

/// BDD：队列上限 fail-closed（防无界排队打爆 DB）——超过 MAX_QUEUED 报 OJ_JOB_CAPACITY。
#[tokio::test(flavor = "current_thread")]
async fn given_queue_full_when_enqueue_then_capacity_error() {
    let db = da().await;
    do_acquire(&db, &acquire("q", "t", "r", "owner", "queue"))
        .await
        .unwrap();
    for _ in 0..MAX_QUEUED {
        let r = do_acquire(&db, &acquire("q", "t", "r", "queued", "queue"))
            .await
            .unwrap();
        assert!(matches!(r, Acquire::Queued { .. }));
    }
    let e = do_acquire(&db, &acquire("q", "t", "r", "one-too-many", "queue"))
        .await
        .unwrap_err();
    assert!(
        format!("{e:?}").contains("OJ_JOB_CAPACITY"),
        "超限须报容量错误：{e:?}"
    );
}

/// 回归：有效租约续期后、队列为空时释放 → 必须是 Done（释放成功）。
/// 曾因 release_core 用 Option 把「成功释放+无排队」编码为 None，被 op 误报 released:false。
#[tokio::test(flavor = "current_thread")]
async fn given_renewed_lease_no_queue_when_release_then_done_not_stale() {
    let db = da().await;
    let k = key("nightly", "t1", "r1");
    let a = do_acquire(&db, &acquire("nightly", "t1", "r1", "inst-A", "skip"))
        .await
        .unwrap();
    let f = match a {
        Acquire::Won { fence, .. } => fence,
        o => panic!("{o:?}"),
    };
    assert!(check_fence_core(&db, &k, f).await.unwrap());
    let _ = check_fence_core(&db, &k, 99999999).await.unwrap();
    assert!(renew_core(&db, &k, f, 30_000).await.unwrap());
    assert_eq!(
        release_core(&db, &k, f).await.unwrap(),
        Release::Done,
        "续期后有效租约、无排队 → Done，不得误报为 Stale"
    );
}
