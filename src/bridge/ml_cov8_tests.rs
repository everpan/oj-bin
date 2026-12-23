#[test]
fn resolve_exports_escape_and_wildcard_and_misc_pure_units() {
    let dir = std::env::temp_dir();
    let esc = super::resolve_exports(
        &dir,
        &serde_json::json!({"./x": "./../escape.js"}),
        "./x",
        false,
    )
    .unwrap_err();
    assert!(esc.contains("escapes package"), "{esc}");
    let wild = super::resolve_exports(
        &dir,
        &serde_json::json!({"./a/*": "./nonexistent/*.js"}),
        "./a/b",
        false,
    );
    assert!(wild.is_err());

    let r: crate::bridge::named_registry::NamedRegistry<u32> = Default::default();
    assert!(r.is_empty());

    let g = crate::bridge::platform::ExecGrant {
        per_module: std::collections::BTreeMap::new(),
        resolver: std::sync::Arc::new(|_| Err("unreachable".to_string())),
    };
    assert!(format!("{g:?}").contains("ExecGrant"));
}

#[tokio::test(flavor = "current_thread")]
async fn op_log_direct_via_bridge_ops_covers_levels_and_fields() {
    let b = crate::bridge::Bridge::new(
        std::sync::Arc::new(crate::bridge::InMemoryAccessor::new()),
        std::sync::Arc::new(crate::bridge::InMemoryKV::new()),
    );
    let r = b.run_with(r#"(() => {
        for (const l of [0, 1, 2, 3]) Deno.core.ops.op_log(l, "cov8-m" + l, l === 1 ? "{\"a\":1}" : "");
        json.ok(true);
    })()"#, crate::bridge::RequestInfo::default()).await.unwrap();
    assert!(String::from_utf8_lossy(&r.body).contains("true"));
}
