use super::*;
use crate::bridge::handle_core::Owner;

#[test]
fn redact_engine_msg_and_track_duplicate_and_evict() {
    assert_eq!(
        redact_engine_msg("x pql-secret y", "pql-secret"),
        "x <pql> y"
    );
    assert_eq!(redact_engine_msg("plain text", "pql-secret"), "plain text");
    assert_eq!(redact_engine_msg("plain text", ""), "plain text");
    assert_eq!(redact_engine_msg(&"a".repeat(350), "").chars().count(), 300);

    let reg = CancelledTicketRegistry::new();
    let owner = || Owner {
        tenant: None,
        user: Some("u1".into()),
        module: None,
        source: "test",
    };
    reg.track("dup-ticket", &owner(), "fp1", &["s".into()], "g1");
    reg.track("dup-ticket", &owner(), "fp2", &["s2".into()], "g2");
    for i in 0..(MAX_TRACKED_TICKETS + 5) {
        reg.track(&format!("t-{i}"), &owner(), "fp", &[], "g");
    }
}
