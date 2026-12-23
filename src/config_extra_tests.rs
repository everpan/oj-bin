use super::*;
use serde_json::json;

#[test]
fn config_pure_helpers_and_fs_default_and_anon_path_serde() {
    assert!(is_http_url("http://a.b/c"));
    assert!(is_http_url("HTTPS://a.b"));
    assert!(!is_http_url("/local/path"));
    assert!(!is_http_url("ftp://a.b"));
    assert!(!is_http_url("c:/dist"));
    assert!(is_sha256_hex(&"a".repeat(64)));
    assert!(!is_sha256_hex(&"g".repeat(64)));
    assert!(!is_sha256_hex("abc"));

    let fs = FsSection::default();
    assert_eq!(fs.root, "data");
    assert!(!fs.readonly);

    // AnonPath：字符串、String visitor、map 形式、未知键报错、非字符串触发 expecting
    let p1: AnonPath = serde_yaml::from_str("\"/auth/*\"").unwrap();
    assert_eq!(p1.path(), "/auth/*");
    let p2: AnonPath = serde_json::from_value(json!("/a/*")).unwrap();
    assert_eq!(p2.path(), "/a/*");
    let p3: AnonPath = serde_json::from_value(json!({"path": "/a/*", "one_layer": true})).unwrap();
    assert!(p3.one_layer());
    assert!(serde_json::from_value::<AnonPath>(json!({"path": "/a/*", "typo_key": 1})).is_err());
    assert!(serde_json::from_value::<AnonPath>(json!(123)).is_err());
    assert!(serde_json::from_value::<AnonPath>(json!({})).is_err());
}

#[test]
fn validate_dynamic_blob_and_http_sso_and_mounts_error_matrix() {
    let mut cfg: Config = serde_yaml::from_str("{}").unwrap();
    assert!(validate_dynamic_blob(&cfg).is_ok());
    let yaml_on =
        "blob: {allow_dynamic_backends: true}\ntenant: {enable: true, require_signed_claim: false}";
    cfg = serde_yaml::from_str(yaml_on).unwrap();
    assert!(validate_dynamic_blob(&cfg).is_err());
    cfg.tenant.require_signed_claim = true;
    assert!(validate_dynamic_blob(&cfg).is_ok());
    cfg.tenant.enable = false;
    assert!(validate_dynamic_blob(&cfg).is_ok());

    // http_sso：未知 kind、非 https 且无 allow_http
    let mk_sso = |body: &str| -> Config {
        serde_yaml::from_str(&format!("http_sso:\n  p1:\n{body}")).unwrap()
    };
    assert!(validate_http_sso(&mk_sso("    kind: banana\n")).is_err());
    assert!(
        validate_http_sso(&mk_sso(
            "    kind: form\n    success_when: {status: 200}\n    login_url: http://x/login\n"
        ))
        .is_err()
    );
    assert!(validate_http_sso(&mk_sso("    kind: form\n    success_when: {status: 200}\n    login_url: http://x/login\n    allow_http: true\n")).is_ok());
    assert!(validate_http_sso(&mk_sso("    kind: cas2\n")).is_err());
    assert!(validate_http_sso(&mk_sso("    kind: form\n")).is_err());
    let colon_name: Config = serde_yaml::from_str(
        "http_sso:\n  'a:b':\n    kind: form\n    success_when: {status: 200}\n",
    )
    .unwrap();
    assert!(validate_http_sso(&colon_name).is_err());

    // mounts：URL scheme / sha256 缺失与非法 / 本地带 sha256 与 cache / web URL / api+web 互斥
    let m = |v: serde_json::Value| -> MountConf { serde_json::from_value(v).unwrap() };
    assert!(validate_mounts(&[m(json!({"prefix": "/a", "api": "ftp://x/a"}))]).is_err());
    assert!(validate_mounts(&[m(json!({"prefix": "/a", "api": "https://x/a"}))]).is_err());
    assert!(
        validate_mounts(&[m(
            json!({"prefix": "/a", "api": "https://x/a", "sha256": "zz"})
        )])
        .is_err()
    );
    assert!(
        validate_mounts(&[m(
            json!({"prefix": "/a", "api": "https://x/a", "sha256": "a".repeat(64)})
        )])
        .is_ok()
    );
    assert!(
        validate_mounts(&[m(
            json!({"prefix": "/a", "api": "./src", "sha256": "a".repeat(64)})
        )])
        .is_err()
    );
    assert!(
        validate_mounts(&[m(
            json!({"prefix": "/a", "api": "./src", "cache": "/tmp/c"})
        )])
        .is_err()
    );
    assert!(validate_mounts(&[m(json!({"prefix": "/a", "web": "https://x/web"}))]).is_err());
    assert!(validate_mounts(&[m(json!({"prefix": "/a", "api": "./a", "web": "./b"}))]).is_err());
    assert!(validate_mounts(&[m(json!({"prefix": "/a"}))]).is_err());
    assert!(validate_mounts(&[m(json!({"prefix": " ", "web": "./b"}))]).is_err());
}

#[test]
fn detect_legacy_server_keys_migration_message_branches() {
    let v: serde_yaml::Value = serde_yaml::from_str("server:\n  app_prefix: /admin\n").unwrap();
    assert!(detect_legacy_server_keys(&v).is_err());

    let v2: serde_yaml::Value = serde_yaml::from_str(
        "server:\n  app_path: ./dist\n  app_prefix: /console\n  app_spa_fallback: true\n  static_sites:\n    - prefix: /docs\n      path: ./public\n      headers:\n        X-Frame: DENY\n        Cache: no-store\n",
    )
    .unwrap();
    let e = detect_legacy_server_keys(&v2).unwrap_err();
    assert!(e.contains("static_sites"), "{e}");
    assert!(e.contains("spa: true"), "{e}");

    // 仅 app_path 无 spa / 无 static_sites headers
    let v3: serde_yaml::Value = serde_yaml::from_str("server:\n  app_path: ./dist\n").unwrap();
    assert!(detect_legacy_server_keys(&v3).is_err());
}
