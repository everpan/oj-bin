use super::*;
use oj_plugin_ffi::{FfiFuture, RString, ready_err, ready_ok};
use std::sync::atomic::{AtomicUsize, Ordering};

static LMODE: AtomicUsize = AtomicUsize::new(0);

extern "C" fn ldap_call(_r: RString) -> FfiFuture {
    match LMODE.load(Ordering::SeqCst) {
        0 => ready_ok(br#"{"ok":true}"#.to_vec()),
        1 => ready_ok(b"not-json".to_vec()),
        _ => ready_err("ldap-down"),
    }
}
static LVT: oj_plugin_ffi::LdapVtable = oj_plugin_ffi::LdapVtable { call: ldap_call };

#[tokio::test(flavor = "current_thread")]
async fn ffi_ldap_backend_new_config_and_call_paths() {
    let cfg = LdapConfig::from_value(&serde_json::json!({})).unwrap();
    let b = FfiLdapBackend::new(&LVT, cfg);
    let _ = b.config();
    LMODE.store(0, Ordering::SeqCst);
    assert!(b.call(serde_json::json!({"op":"ping"})).await.is_ok());
    LMODE.store(1, Ordering::SeqCst);
    assert!(b.call(serde_json::json!({"op":"ping"})).await.is_err());
    LMODE.store(2, Ordering::SeqCst);
    assert!(b.call(serde_json::json!({"op":"ping"})).await.is_err());
}
