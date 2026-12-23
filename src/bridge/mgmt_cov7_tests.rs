use super::*;

fn entry(by: &str) -> MgmtEntry {
    MgmtEntry {
        registered_by: Some(by.to_string()),
        registered_at_ms: 1,
        dsn_redacted: "redis://***".into(),
        handle: serde_json::json!(1),
        ops: HashMap::new(),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn mgmt_insert_caps_owner_flags_and_gate_busy() {
    let r = MgmtRegistry::new(10, 1);
    r.insert("c1".into(), entry("u1")).unwrap();
    assert_eq!(r.registered_by_of("c1").as_deref(), Some("u1"));
    assert!(r.registered_by_of("missing").is_none());
    assert!(r.insert("c1".into(), entry("u1")).is_err());
    assert!(r.insert("c2".into(), entry("u1")).is_err());

    let r2 = MgmtRegistry::new(1, 10);
    r2.insert("a".into(), entry("u1")).unwrap();
    assert!(r2.insert("b".into(), entry("u2")).is_err());

    let mut permits = Vec::new();
    for _ in 0..CALL_CONCURRENCY {
        permits.push(r2.try_gate("a").unwrap());
    }
    assert!(r2.try_gate("a").is_err());
    drop(permits);
}
