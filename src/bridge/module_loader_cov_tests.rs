use super::*;

#[test]
fn not_exported_err_with_and_without_keys() {
    let keys: Vec<String> = vec!["./a".into(), "./b".into()];
    let s = not_exported_err(Path::new("/tmp/pkg"), "./c", keys.iter());
    assert!(s.contains("./c") && s.contains("./a, ./b"), "{s}");
    let empty: Vec<String> = Vec::new();
    let s2 = not_exported_err(Path::new("/tmp/pkg"), ".", empty.iter());
    assert!(s2.ends_with("package.json"), "{s2}");
}
