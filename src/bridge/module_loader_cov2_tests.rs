use super::*;
use crate::bridge::module_scan::ModuleEntry;
use std::path::{Path, PathBuf};

#[test]
fn pure_path_helpers_and_resolve_relative_tails() {
    assert_eq!(
        shim_specifier("node:fs").unwrap().as_str(),
        "ojshim:node:fs"
    );
    assert_eq!(shim_specifier("path").unwrap().as_str(), "ojshim:node:path");
    assert_eq!(
        normalize_lexically(Path::new("a/b/../c/./d")),
        PathBuf::from("a/c/d")
    );
    assert_eq!(
        normalize_lexically(Path::new("../x")),
        PathBuf::from("../x")
    );
    let ref_url = if cfg!(windows) {
        "file:///C:/tmp/ojcov/src/mod/a.ts?v=12"
    } else {
        "file:///tmp/ojcov/src/mod/a.ts?v=12"
    };
    assert!(referrer_dir(ref_url).unwrap().ends_with("src/mod"));
    assert!(referrer_dir("not a url").is_err());
    assert!(referrer_dir("ojshim:node:fs").is_err());

    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    std::fs::write(base.join("foo.ts"), "export const a = 1;").unwrap();
    std::fs::write(base.join("bar.js"), "export const b = 1;").unwrap();
    std::fs::create_dir_all(base.join("pkg")).unwrap();
    std::fs::write(base.join("pkg/index.js"), "module.exports = {};").unwrap();
    std::fs::write(base.join("plain"), "x").unwrap();

    assert_eq!(
        resolve_relative(base, "plain", true).unwrap(),
        base.join("plain")
    );
    assert_eq!(
        resolve_relative(base, "foo", true).unwrap(),
        base.join("foo.ts")
    );
    assert_eq!(
        resolve_relative(base, "bar", true).unwrap(),
        base.join("bar.js")
    );
    assert_eq!(
        resolve_relative(base, "pkg", false).unwrap(),
        base.join("pkg/index.js")
    );
    assert!(
        resolve_relative(base, "missing", false)
            .unwrap_err()
            .contains("tried [")
    );

    assert!(unknown_module_err("#/x/y", "x", "scope", &[]).contains("scope"));
    assert!(
        unknown_module_err("#/x/y", "x", "scope", &["a".into(), "b".into()])
            .contains("现有模块：[a, b]")
    );
}

#[test]
fn resolve_alias_all_index_and_nons_index_branches() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("src");
    let mod_dir = root.join("okmod");
    std::fs::create_dir_all(mod_dir.join("sub")).unwrap();
    std::fs::write(root.join("manifest.yaml"), "name: root\n").unwrap();
    std::fs::write(mod_dir.join("manifest.yaml"), "name: realname\n").unwrap();
    std::fs::write(mod_dir.join("f.ts"), "export const f = 1;").unwrap();
    let from_dir = mod_dir.join("sub");

    assert!(
        resolve_alias("#/okmod/f.ts", &from_dir, &root, false, None)
            .unwrap_err()
            .contains("release")
    );
    assert!(
        resolve_alias("#/a//b", &from_dir, &root, true, None)
            .unwrap_err()
            .contains("空段")
    );

    let empty_root = dir.path().join("isolated");
    std::fs::create_dir_all(&empty_root).unwrap();
    assert!(resolve_alias("#/okmod/f.ts", &empty_root, &empty_root, true, None).is_err());

    assert!(resolve_alias("#/othermod/f.ts", &from_dir, &root, true, None).is_err());
    let ok = resolve_alias("#/okmod/f.ts", &from_dir, &root, true, None).unwrap();
    assert_eq!(ok.file_name().unwrap(), "f.ts");

    let mut modules = std::collections::BTreeMap::new();
    modules.insert(
        "realname".to_string(),
        ModuleEntry {
            root: mod_dir.clone(),
            version: "1.0.0".into(),
            prefix: "realname".into(),
        },
    );
    let idx = ModuleIndex {
        base: root.clone(),
        modules,
    };
    assert!(
        resolve_alias("#/realname", &from_dir, &root, true, Some(&idx))
            .unwrap_err()
            .contains("只给了模块名")
    );
    assert!(resolve_alias("#/realname/f.ts", &from_dir, &root, true, Some(&idx)).is_ok());
    assert!(
        resolve_alias("#/unknownmod/f.ts", &from_dir, &root, true, Some(&idx))
            .unwrap_err()
            .contains("模块索引")
    );
}
