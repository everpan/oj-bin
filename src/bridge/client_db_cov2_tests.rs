use super::*;
use crate::bridge::{Bridge, InMemoryAccessor, InMemoryKV};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn guarded_connect_ok_err_and_lockout_arms() {
    let b = Bridge::new(
        Arc::new(InMemoryAccessor::new()),
        Arc::new(InMemoryKV::new()),
    );
    let st = b.stable();
    let ok = guarded_connect(&st, "sqlite::memory:", "cov-owner-ok").await;
    assert!(ok.is_ok(), "sqlite guarded_connect expected ok");
    drop(ok);
    let bad = guarded_connect(&st, "no-such-scheme://x", "cov-owner-bad").await;
    assert!(bad.is_err());

    for _ in 0..64 {
        if st.client_dbs.dial_allowed("cov-owner-lock").is_err() {
            break;
        }
        st.client_dbs.note_dial("cov-owner-lock", false);
    }
    assert!(st.client_dbs.dial_allowed("cov-owner-lock").is_err());
    let blocked = guarded_connect(&st, "sqlite::memory:", "cov-owner-lock").await;
    match blocked {
        Ok(_) => panic!("expected lockout"),
        Err(e) => assert!(e.contains("blocked")),
    }
}
