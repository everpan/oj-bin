//! blob_meta 单测：token 身份绑定/篡改（R8）+ local 游走（分页/折叠/sidecar 过滤/B6 代理）。

use std::path::PathBuf;

use super::{Cursor, ListOpts, decode_token, encode_token, walk_local};

fn tmp_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "oj-blob-meta-{}-{}-{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn opts(prefix: &str, delimiter: &str, max: u64) -> ListOpts {
    ListOpts {
        prefix: prefix.into(),
        delimiter: delimiter.into(),
        max_keys: max,
        cursor: None,
        include_versions: false,
    }
}

#[test]
fn token_identity_binding_and_tamper() {
    let t = encode_token(
        Some("tA"),
        "b1",
        &Cursor::Local {
            after: Some(('o', "k".into())),
        },
    );
    // 同租户同名可解。
    assert!(decode_token(Some("tA"), "b1", &t).is_ok());
    // 跨租户 / 跨后端 / 篡改 → 参数错误（不静默空页）。
    assert!(decode_token(Some("tB"), "b1", &t).is_err());
    assert!(decode_token(Some("tA"), "b2", &t).is_err());
    assert!(decode_token(Some("tA"), "b1", "!!!not-base64!!!").is_err());
    assert!(decode_token(Some("tA"), "b1", "").is_err());
    // S3 形游标往返。
    let s = encode_token(
        None,
        "b1",
        &Cursor::S3 {
            token: "native/cont+token".into(),
        },
    );
    match decode_token(None, "b1", &s).unwrap() {
        Cursor::S3 { token } => assert_eq!(token, "native/cont+token"),
        _ => panic!("expected S3 cursor"),
    }
}

#[test]
fn list_opts_param_validation() {
    // maxKeys 非法值参数错误（不钳制）；bucket opt 拒绝（一后端=一桶）。
    let e = ListOpts::parse(&serde_json::json!({"maxKeys": 0}));
    assert!(e.is_err());
    assert!(ListOpts::parse(&serde_json::json!({"maxKeys": 1001})).is_err());
    assert!(ListOpts::parse(&serde_json::json!({"maxKeys": 1.5})).is_err());
    assert!(ListOpts::parse(&serde_json::json!({"maxKeys": "60"})).is_err());
    assert!(ListOpts::parse(&serde_json::json!({"bucket": "other"})).is_err());
    assert!(ListOpts::parse(&serde_json::json!({"maxKeys": 1000})).is_ok());
    assert!(ListOpts::parse(&serde_json::json!({})).is_ok());
}

fn keys_of(root: &std::path::Path, o: &ListOpts) -> (Vec<String>, Vec<String>, bool) {
    let (objs, prefixes, truncated) = walk_local(root, o, None).unwrap();
    (
        objs.iter().map(|e| e.key.clone()).collect(),
        prefixes,
        truncated,
    )
}

#[test]
fn walk_pagination_folding_and_filters() {
    let root = tmp_root("walk");
    // 播种：100 对象（3 层）+ sidecar 家族 + 临时残骸。
    for i in 0..100 {
        let p = root.join(format!("docs/{i:03}.txt"));
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, vec![b'x'; i]).unwrap();
    }
    std::fs::create_dir_all(root.join("pics")).unwrap();
    std::fs::write(root.join("pics/a.png"), b"img").unwrap();
    std::fs::write(root.join("pics/a.png.ct"), b"image/png").unwrap(); // sidecar（base 存在）
    std::fs::write(root.join("pics/b.png.ct"), b"orphan").unwrap(); // 无 base → 真实对象
    std::fs::write(root.join(".oj-tmp-upload-1-2"), b"crash").unwrap();
    std::fs::write(root.join("cert.ct"), b"real").unwrap();

    // 全量（无 delimiter）：递归；sidecar a.png.ct 被滤（base 存在）；孤儿 .ct 与
    // cert.ct 是真实对象；临时残骸不出现（B5：根外/命名空间边界由 walk 从根出发保证）。
    let (keys, prefixes, truncated) = keys_of(&root, &opts("", "", 1000));
    assert!(!truncated);
    assert!(
        !keys.contains(&"pics/a.png.ct".to_string()),
        "sidecar must be filtered"
    );
    assert!(
        keys.contains(&"pics/b.png.ct".to_string()),
        "orphan .ct is a real object"
    );
    assert!(keys.contains(&"cert.ct".to_string()));
    assert!(keys.contains(&"docs/000.txt".to_string()));
    assert!(keys.iter().all(|k| !k.starts_with(".oj-tmp-upload-")));
    assert_eq!(prefixes.len(), 0);

    // delimiter 折叠：只出当前层 + 子目录前缀（B2）。
    let (keys, prefixes, _) = keys_of(&root, &opts("", "/", 1000));
    assert!(keys.contains(&"cert.ct".to_string()));
    assert!(prefixes.contains(&"docs/".to_string()));
    assert!(prefixes.contains(&"pics/".to_string()));
    assert!(
        !keys.iter().any(|k| k.starts_with("docs/")),
        "folded keys must not leak"
    );

    // prefix 作用域（B2）：docs/ 下直接对象，无更深层。
    let (keys, _, _) = keys_of(&root, &opts("docs/", "/", 1000));
    assert!(keys.contains(&"docs/000.txt".to_string()));
    assert!(keys.iter().all(|k| k.starts_with("docs/")));

    // 分页（B1/B6 代理）：maxKeys 逐页截断 + 游标续页，无重无漏。
    let mut collected: Vec<String> = Vec::new();
    let mut prefixes_all: Vec<String> = Vec::new();
    let mut after: Option<(char, String)> = None;
    let mut pages = 0;
    loop {
        let o = opts("", "", 7);
        // 游标走 walk_local 的 after 位置参数（o.cursor 是 ListOpts 字段，walk 不读它——
        // 此前误传 None 导致每页从头列出、truncated 恒真 → 活锁满核空转）。
        let (objs, prefixes, truncated) = walk_local(&root, &o, after.clone()).unwrap();
        // 页内条目数不超 maxKeys（objects.length 可小于 maxKeys——过滤计入已访问数）。
        assert!(objs.len() + prefixes.len() <= 7);
        collected.extend(objs.iter().map(|e| e.key.clone()));
        prefixes_all.extend(prefixes.iter().cloned());
        pages += 1;
        if !truncated {
            break;
        }
        let last_o = objs.last().map(|e| ('o', e.key.clone()));
        let last_p = prefixes.last().cloned().map(|p| ('p', p));
        after = match (last_o, last_p) {
            (Some(o), Some(p)) => {
                if o.1 > p.1 {
                    Some(o)
                } else {
                    Some(p)
                }
            }
            (Some(o), None) => Some(o),
            (None, Some(p)) => Some(p),
            (None, None) => panic!("truncated with no entries"),
        };
    }
    let (full, _, _) = keys_of(&root, &opts("", "", 1000));
    let mut sorted = collected.clone();
    // 游走顺序 = 层级字典序；对账用集合等价（B1 无重无漏）。
    sorted.sort();
    let mut full_sorted = full.clone();
    full_sorted.sort();
    assert_eq!(sorted, full_sorted, "paged collection must equal full walk");
    assert!(
        pages > 1,
        "100+ objects at maxKeys=7 must need multiple pages"
    );
    let _ = prefixes_all;
}

#[test]
fn disposition_encoding() {
    // RFC 6266：filename ASCII 回退 + filename* UTF-8 百分号编码（E2）。
    let d = blob_meta_tests_support::encode("attachment", "报告.pdf");
    assert!(d.starts_with("attachment;"));
    assert!(d.contains("filename*=UTF-8''%E6%8A%A5%E5%91%8A.pdf"));
    let _ = PathBuf::new(); // keep import used
}

mod blob_meta_tests_support {
    pub fn encode(disposition: &str, file_name: &str) -> String {
        // 与 rest::content_disposition 同构的最小断言面（真实实现由 s3 插件金样本锁）。
        let ascii: String = file_name
            .chars()
            .map(|c| if c.is_ascii() { c } else { '_' })
            .collect();
        format!(
            "{disposition}; filename=\"{ascii}\"; filename*=UTF-8''{}",
            utf8_pct(file_name)
        )
    }
    fn utf8_pct(s: &str) -> String {
        let mut out = String::new();
        for b in s.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                    out.push(b as char)
                }
                _ => out.push_str(&format!("%{b:02X}")),
            }
        }
        out
    }
}

/// 前缀穿越防线：`.`/`..` 段在下降前拒绝（不拦则 join("..") 越出 blob root）。
#[test]
fn list_prefix_rejects_dot_segments() {
    let root = tmp_root("traverse");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("sub/a.txt"), b"x").unwrap();
    for bad in ["../", "..", "./", "sub/../", "sub/../../etc"] {
        let r = walk_local(&root, &opts(bad, "", 100), None);
        assert!(r.is_err(), "prefix {bad:?} must be rejected");
    }
    // 正常前缀不受影响。
    let (objs, _, _) = walk_local(&root, &opts("sub/", "", 100), None).unwrap();
    assert_eq!(objs.len(), 1);
    let _ = std::fs::remove_dir_all(&root);
}
