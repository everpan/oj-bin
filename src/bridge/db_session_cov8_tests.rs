use super::*;

#[test]
fn reserve_per_owner_cap_and_cancel_reservation() {
    let cfg = DbSessionSection {
        enabled: true,
        max_sessions: 5,
        max_per_owner: 1,
        ..Default::default()
    };
    let audit = std::sync::Arc::new(crate::bridge::audit::AuditStore::new(
        &crate::bridge::db_policy::AuditSection::default(),
    ));
    let reg = TxSessionRegistry::new(cfg, audit);
    let owner = Owner {
        tenant: Some("t1".into()),
        user: Some("u1".into()),
        module: None,
        source: "http",
    };
    reg.reserve(&owner).unwrap();
    let err = reg.reserve(&owner).unwrap_err();
    assert!(err.to_string().contains("per-caller limit"));
    reg.cancel_reservation(&owner);
    reg.cancel_reservation(&owner);
    reg.reserve(&owner).unwrap();
}
