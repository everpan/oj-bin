use super::*;

#[test]
fn local_alias_flags_and_specifier_scanner_edge_paths() {
    assert!(is_local("#root/mod"));
    assert!(is_local("./a"));
    assert!(is_local("../b"));
    assert!(!is_local("lodash"));
    assert!(is_alias("#x"));
    assert!(!is_alias("./x"));
    assert!(is_relative("./x"));
    assert!(is_relative("../x"));
    assert!(!is_relative("x"));

    let _ = specifier_spans("const s = \"unclosed");
    let _ = specifier_spans("import(// webpack\n \"./a\")");
    let _ = specifier_spans(r#"import("./a\"b")"#);
    let _ = specifier_spans("import(\"./unclosed");
    let _ = specifier_spans("import(\"./x\" + suffix)");
}
