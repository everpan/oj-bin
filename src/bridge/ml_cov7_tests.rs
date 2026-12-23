use super::*;

#[test]
fn pick_pkg_entry_and_shim_source_pure_arms() {
    let ex = |_: &str| true;
    assert_eq!(
        pick_target(
            &serde_json::json!({"other": "./a.js"}),
            false,
            "",
            &ex,
            true
        ),
        None
    );
    assert_eq!(
        pick_target(&serde_json::json!(42), false, "", &ex, true),
        None
    );
    let _ = pick_target(
        &serde_json::json!({"require": "./r.js", "import": "./i.js"}),
        true,
        "",
        &ex,
        true,
    );
    let _ = pick_target(
        &serde_json::json!({"require": "./r.js", "import": "./i.js"}),
        false,
        "",
        &ex,
        true,
    );

    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    std::fs::write(root.join("index.js"), "export default 1").unwrap();
    assert!(pkg_entry(root).unwrap().ends_with("index.js"));

    let d2 = tempfile::tempdir().unwrap();
    let r2 = d2.path();
    std::fs::write(r2.join("m.js"), "1").unwrap();
    std::fs::write(
        r2.join("package.json"),
        r#"{"module":"missing.js","main":"./m.js"}"#,
    )
    .unwrap();
    assert!(pkg_entry(r2).unwrap().ends_with("m.js"));

    let d3 = tempfile::tempdir().unwrap();
    std::fs::write(d3.path().join("package.json"), r#"{"module":"missing.js"}"#).unwrap();
    assert!(pkg_entry(d3.path()).is_err());

    for f in crate::bridge::BRIDGE_LAZY_ESM.iter() {
        let _ = shim_impl_source(f.specifier);
    }
    assert!(shim_impl_source("ojshim:definitely-not-embedded").is_err());
}
