use super::*;

#[tokio::test(flavor = "current_thread")]
async fn register_inner_gate_and_param_error_envelopes() {
    let r_on = Arc::new(BlobDynamicRegistry::new(
        None,
        BlobDynamicCfg {
            allow: true,
            max_per_tenant: 4,
            deny_private: false,
        },
    ));
    let s = register_inner(r_on.clone(), None, Some("t1"), true, "foo", "{}").await;
    assert!(s.contains("not_supported"), "{s}");
    let s = register_inner(r_on.clone(), None, Some("t1"), false, "default", "{}").await;
    assert!(s.contains("name_conflict"), "{s}");
    let s = register_inner(r_on, None, Some("t1"), false, "foo", "{bad json").await;
    assert!(s.contains("param") || s.contains("cfg"), "{s}");
}
