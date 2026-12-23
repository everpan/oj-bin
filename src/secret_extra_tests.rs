use super::*;
use base64::Engine;
use serde_yaml::Value;

#[test]
fn secret_seal_open_roundtrip_and_envelope_errors() {
    let (priv_pem, pub_pem) = keygen().unwrap();
    let sealed = seal(&pub_pem, "秘密 rocket").unwrap();
    assert!(is_sealed(&sealed));
    assert_eq!(open(&priv_pem, &sealed).unwrap(), "秘密 rocket");
    // 裸 base64url 也接受
    let raw = sealed
        .strip_prefix("ENC[")
        .unwrap()
        .strip_suffix(']')
        .unwrap()
        .to_string();
    assert_eq!(open(&priv_pem, &raw).unwrap(), "秘密 rocket");

    // 非 UTF-8 / 短 envelope / 不支持 alg 版本
    let short = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([2u8]);
    assert!(open_pem(&parse_private_key(&priv_pem).unwrap(), &short).is_err());
    let mut bad_alg = vec![VERSION_EC, 99u8];
    bad_alg.extend([0u8; 60]);
    let tok_alg = format!(
        "ENC[{}]",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&bad_alg)
    );
    let e = open(&priv_pem, &tok_alg).unwrap_err();
    assert!(e.contains("unsupported"), "{e}");

    // 篡改密文最后一字节 -> GCM 认证失败
    let mut env_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw)
        .unwrap();
    let n = env_bytes.len();
    env_bytes[n - 1] ^= 0xff;
    let tampered = format!(
        "ENC[{}]",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&env_bytes)
    );
    let e2 = open(&priv_pem, &tampered).unwrap_err();
    assert!(
        e2.contains("aes-gcm open failed") || e2.contains("utf-8"),
        "{e2}"
    );
}

#[test]
fn secret_decrypt_tree_and_key_parsers_cover_error_branches() {
    let (priv_pem, pub_pem) = keygen().unwrap();
    let key = parse_private_key(&priv_pem).unwrap();
    let pk = parse_public_key(&pub_pem).unwrap();
    assert_eq!(public_of(&key).0, pk.0);
    let s1 = seal_pub(&pk, "v1").unwrap();
    let s2 = seal_pub(&pk, "v2").unwrap();

    let mut doc: Value =
        serde_yaml::from_str(&format!("a: {s1}\nlist:\n  - {s2}\nplain: x\n")).unwrap();
    assert!(has_sealed(&doc));
    let n = decrypt_tree(&mut doc, &key).unwrap();
    assert_eq!(n, 2);
    assert_eq!(doc["a"], Value::String("v1".into()));

    // 键位密封 -> fail-closed 报错
    let mut bad_key_doc: Value = serde_yaml::from_str(&format!("{s1}: v\n")).unwrap();
    assert!(decrypt_tree(&mut bad_key_doc, &key).is_err());

    // Tagged 值：has_sealed + decrypt_tree 覆盖 Value::Tagged 分支
    let tagged_yaml = format!("t: !mytag {s2}\n");
    let mut tdoc: Value = serde_yaml::from_str(&tagged_yaml).unwrap();
    if has_sealed(&tdoc) {
        let _ = decrypt_tree(&mut tdoc, &key);
    }

    // keygen_ed25519
    let (ed_pem, ed_pk) = keygen_ed25519().unwrap();
    assert!(ed_pem.contains("PRIVATE KEY"));
    assert_eq!(ed_pk.len(), 32);

    // PEM 解析错误分支：头尾不匹配、base64 非法、长度非 32、RSA 拒绝
    let bad_end = format!("-----BEGIN {EC_PRIV_LABEL}-----\nAAAA\n-----END WRONG-----");
    assert!(parse_private_key(&bad_end).is_err());
    let bad_b64 =
        format!("-----BEGIN {EC_PRIV_LABEL}-----\n!!!not-b64!!!\n-----END {EC_PRIV_LABEL}-----");
    assert!(parse_private_key(&bad_b64).is_err());
    let short_pem = format!("-----BEGIN {EC_PRIV_LABEL}-----\nAAAA\n-----END {EC_PRIV_LABEL}-----");
    assert!(parse_private_key(&short_pem).is_err());
    assert!(parse_public_key(&bad_b64.replace(EC_PRIV_LABEL, EC_PUB_LABEL)).is_err());
    let short_pub = format!("-----BEGIN {EC_PUB_LABEL}-----\nAAAA\n-----END {EC_PUB_LABEL}-----");
    assert!(parse_public_key(&short_pub).is_err());
    assert!(
        parse_public_key("-----BEGIN RSA PUBLIC KEY-----\nAAAA\n-----END RSA PUBLIC KEY-----")
            .is_err()
    );
    assert!(parse_private_key("random garbage").is_err());
}

#[test]
fn secret_load_paths_cover_relative_absolute_and_missing() {
    let _guard = super::tests::ENV_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    unsafe {
        std::env::remove_var(ENV_KEY);
        std::env::remove_var(ENV_KEY_FILE);
    }
    let (priv_pem, pub_pem) = keygen().unwrap();
    let dir = std::env::temp_dir().join(format!("oj-sec-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let rel_name = format!("k-{}.pem", std::process::id());
    std::fs::write(dir.join(&rel_name), &priv_pem).unwrap();
    let pub_path = dir.join(format!("p-{}.pem", std::process::id()));
    std::fs::write(&pub_path, &pub_pem).unwrap();

    // 相对 config_dir 路径 + 绝对路径 + 文件缺失 + 公钥文件加载
    assert!(load_private_key(Some(&rel_name), &dir).is_ok());
    assert!(
        load_private_key(
            Some(pub_path.parent().unwrap().join(&rel_name).to_str().unwrap()),
            &dir
        )
        .is_ok()
    );
    assert!(load_private_key(Some("nonexistent-key.pem"), &dir).is_err());
    assert!(load_public_key(&pub_path).is_ok());
    assert!(load_public_key(&dir.join("nope-pub.pem")).is_err());
    assert!(load_private_key(Some("   "), &dir).is_err());
    // 目录存在但内容坏 -> parse 错误包装分支
    std::fs::write(dir.join(&rel_name), "not a pem").unwrap();
    assert!(load_private_key(Some(&rel_name), &dir).is_err());

    let _ = std::fs::remove_dir_all(&dir);
}
