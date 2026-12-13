//! REQ-HNSW 向量网关单测（BDD）：纯校验核 + 进度票据注册表。
//! 端到端网关装配在 oj/tests/e2e.rs（mini-vector 夹具）。

use super::vector::{
    MAX_TRACKED_TICKETS, ProgressState, VectorProgressRegistry, validate_collection,
    validate_dimension, validate_metric,
};

/// 白名单命中放行（fail-open WHERE allowed）。
#[test]
fn given_allowed_collection_when_validate_then_ok() {
    let allowed = vec!["docs".to_string(), "images".to_string()];
    assert!(validate_collection("docs", &allowed).is_ok());
    assert_eq!(
        validate_collection("secret", &allowed),
        Err(vec!["secret".to_string()])
    );
}

/// 空白名单 = 一切 collection 被拒（fail-closed）。
#[test]
fn given_empty_whitelist_when_validate_then_all_denied() {
    assert_eq!(
        validate_collection("anything", &[]),
        Err(vec!["anything".to_string()])
    );
}

/// 维度：0 与超上限拒，合法区间放行。
#[test]
fn given_out_of_bounds_dimension_when_validate_then_rejected() {
    assert_eq!(validate_dimension(0, 4096), Err(0));
    assert_eq!(validate_dimension(4097, 4096), Err(4097));
    assert!(validate_dimension(1, 4096).is_ok());
    assert!(validate_dimension(768, 4096).is_ok());
}

/// metric 白名单：cosine/l2/ip 放行，其余拒绝。
#[test]
fn given_bad_metric_when_validate_then_rejected() {
    assert!(validate_metric("cosine").is_ok());
    assert!(validate_metric("l2").is_ok());
    assert_eq!(validate_metric("ip"), Ok(()));
    assert_eq!(validate_metric("hamming"), Err("hamming".to_string()));
}

/// 进度票据注册表：start(pending) → update(running) → update(done)，状态机与计数落盘（进程级共享形态）。
#[test]
fn given_ticket_when_progress_then_state_machine_persists() {
    let reg = VectorProgressRegistry::new();
    assert!(reg.snapshot("vt-none").is_none(), "未知票可见: 无");

    reg.start("vt-1", 100);
    let p = reg.snapshot("vt-1").expect("started ticket");
    assert_eq!(p.state, ProgressState::Pending, "start 落 pending");
    assert_eq!(p.total, 100);
    assert_eq!(p.processed, 0);

    reg.update("vt-1", 40, 100, ProgressState::Running);
    let p = reg.snapshot("vt-1").unwrap();
    assert_eq!(p.state, ProgressState::Running);
    assert_eq!(p.processed, 40);

    reg.update("vt-1", 100, 100, ProgressState::Done);
    let done = reg.snapshot("vt-1").unwrap();
    assert_eq!(done.state, ProgressState::Done, "终态可查");
    assert_eq!(done.processed, 100);

    reg.forget("vt-1");
    assert!(reg.snapshot("vt-1").is_none(), "回收后可查: 无");
}

/// 评审回归：票据注册表有界——超过 MAX_TRACKED_TICKETS 后最老 ticket 被淘汰，
/// 最新 ticket 仍可查，长跑进程不无限涨内存。
#[test]
fn progress_registry_evicts_oldest_beyond_cap() {
    let reg = VectorProgressRegistry::new();
    for i in 0..=MAX_TRACKED_TICKETS {
        reg.start(&format!("vt-{i}"), 10);
    }
    assert!(reg.snapshot("vt-0").is_none(), "最老票据应被淘汰");
    assert!(reg.snapshot("vt-1").is_some(), "容量边界内的次老票据保留");
    assert!(
        reg.snapshot(&format!("vt-{MAX_TRACKED_TICKETS}")).is_some(),
        "最新票据保留"
    );
}
