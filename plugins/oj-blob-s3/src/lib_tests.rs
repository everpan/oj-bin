use super::*;
use object_store::{ObjectStore, PutPayload};

/// cfg 校验离线路径：bucket/region 必填 fail-fast。
#[test]
fn build_store_requires_bucket_and_region() {
    let missing_bucket = S3Cfg {
        bucket: None,
        region: Some("us-east-1".into()),
        ..Default::default()
    };
    assert!(build_store(&missing_bucket).is_err());
    let missing_region = S3Cfg {
        bucket: Some("b".into()),
        region: None,
        ..Default::default()
    };
    assert!(build_store(&missing_region).is_err());
    // 仅 bucket+region 可离线构造（build 不触网）。
    let ok = S3Cfg {
        bucket: Some("my-bucket".into()),
        region: Some("us-east-1".into()),
        ..Default::default()
    };
    assert!(build_store(&ok).is_ok());
}

/// http 端点的离线回归闸：明文端点必须走到**网络**阶段（连不上 → 报错里含 connect/sending），
/// 而不是「建请求」阶段被拒。后者 = object_store 默认 `allow_http=false` →
/// reqwest `https_only(true)` → `builder error for url`，正是 MinIO 明文端点全废的那个
/// 100% 断链（详见 plane/apps/api-oj/docs/poc-report.md §G④-a）。
/// 不联网：打本机一个必然关闭的端口，只断言错误**类别**。
#[tokio::test]
async fn http_endpoint_reaches_network_not_url_builder() {
    let cfg = S3Cfg {
        driver: "s3".into(),
        endpoint: Some("http://127.0.0.1:1".into()),
        bucket: Some("b".into()),
        region: Some("us-east-1".into()),
        access_key: Some("k".into()),
        secret_key: Some("s".into()),
        path_style: true,
        ..Default::default()
    };
    let store = build_store(&cfg).expect("build");
    let err = store
        .put(&os_path("x.txt").unwrap(), PutPayload::from(b"x".to_vec()))
        .await
        .expect_err("closed port must fail")
        .to_string();
    assert!(
        !err.contains("builder error"),
        "http 端点被建请求阶段拒绝（allow_http 未放开）: {err}"
    );
}

#[test]
fn valid_key_rejects_traversal_and_absolute() {
    for bad in ["../x", "a/../b", "", "/abs", "a//b", "a\\b"] {
        assert!(!valid_key(bad), "{bad}");
    }
    assert!(valid_key("a/b.png"));
}

/// versions 的 prefix 是前缀匹配：共享前缀的其他 key（"ab"、"a/old.txt"）必须
/// 被 Key == key 精确过滤掉；DeleteMarker 同口径；输出 lastModifiedMs 倒序。
#[test]
fn version_rows_filters_exact_key() {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListVersionsResult>
  <Version><Key>a</Key><VersionId>v1</VersionId><IsLatest>true</IsLatest><LastModified>2024-01-01T00:00:00.000Z</LastModified><Size>3</Size><ETag>"e1"</ETag></Version>
  <Version><Key>ab</Key><VersionId>v2</VersionId><IsLatest>true</IsLatest><LastModified>2024-01-02T00:00:00.000Z</LastModified><Size>4</Size><ETag>"e2"</ETag></Version>
  <DeleteMarker><Key>a/old.txt</Key><VersionId>v3</VersionId><IsLatest>true</IsLatest><LastModified>2024-01-03T00:00:00.000Z</LastModified></DeleteMarker>
  <DeleteMarker><Key>a</Key><VersionId>v0</VersionId><IsLatest>false</IsLatest><LastModified>2023-12-31T00:00:00.000Z</LastModified></DeleteMarker>
</ListVersionsResult>"#;
    let rows = version_rows(xml, "a");
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0]["versionId"], "v1");
    assert_eq!(rows[1]["versionId"], "v0");
    assert_eq!(rows[1]["isDeleteMarker"], true);
    assert!(version_rows(xml, "missing").is_empty());
}

/// upload_url 信封必须是**合法 JSON**：URL 含非 ASCII（Rust `{:?}` 会产出 `\u{…}`
/// 转义，非 JSON——宿主 JSON.parse 炸，即本信封改走 serde_json 的原因）。
#[test]
fn upload_url_envelope_is_valid_json_for_non_ascii_urls() {
    let u = "https://b.s3.amazonaws.com/oj/键.png?X-Amz-Signature=abc&x=%E9%94%AE";
    let v: serde_json::Value =
        serde_json::from_slice(&upload_url_envelope(u)).expect("must be valid JSON");
    assert_eq!(v["url"], u, "{v}");
}

/// 真实 s3 e2e（env-gated）：`OJ_TEST_S3 = endpoint|bucket|region|access|secret|path_style`
/// 未设置 → 跳过（不进网络）。
#[tokio::test(flavor = "multi_thread")]
async fn real_s3_roundtrip_via_vtable() {
    let Ok(dsn) = std::env::var("OJ_TEST_S3") else {
        eprintln!("skip: OJ_TEST_S3 unset");
        return;
    };
    let p: Vec<&str> = dsn.split('|').collect();
    assert!(
        p.len() >= 5,
        "OJ_TEST_S3 = endpoint|bucket|region|access|secret|path_style"
    );
    let cfg = serde_json::json!({
        "driver": "s3",
        "root": "",
        "endpoint": p[0],
        "bucket": p[1],
        "region": p[2],
        "access_key": p[3],
        "secret_key": p[4],
        "path_style": p.get(5).map(|s| *s == "true").unwrap_or(true),
    })
    .to_string();
    let desc = match std::result::Result::from(init(host(), RString::from(cfg.as_str()))) {
        Ok(d) => d,
        Err(e) => panic!("init failed: {}", &e[..]),
    };
    assert_eq!(&desc.name[..], "blob-s3");

    let bytes = drive(&mut connect(
        RString::from("default"),
        RString::from(cfg.as_str()),
    ))
    .await
    .expect("connect");
    let handle = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["handle"]
        .as_u64()
        .unwrap();

    let key = format!("oj-test/{}.bin", std::process::id());
    drive(&mut put(
        handle,
        RString::from(key.as_str()),
        crate::tests::rbytes(b"hello-s3"),
        RString::from("application/octet-stream"),
    ))
    .await
    .expect("put");
    let got = drive(&mut get(handle, RString::from(key.as_str())))
        .await
        .expect("get");
    assert_eq!(got, b"hello-s3");
    let u = drive(&mut url(handle, RString::from(key.as_str())))
        .await
        .expect("url");
    assert!(
        String::from_utf8(u).unwrap().starts_with("http"),
        "presigned url"
    );
    drive(&mut del(handle, RString::from(key.as_str())))
        .await
        .expect("del");
    assert!(
        drive(&mut get(handle, RString::from(key.as_str())))
            .await
            .is_err()
    );

    close(handle);
}

pub(crate) extern "C" fn test_log(_level: u8, _msg: RString) {}
pub(crate) extern "C" fn test_deliver(_topic: RString, _payload: RBytes) {}

fn host() -> RArc<HostContext> {
    RArc::new(HostContext {
        log: crate::tests::test_log,
        deliver: crate::tests::test_deliver,
    })
}

pub(crate) fn rbytes(b: &[u8]) -> RBytes {
    let mut v = RBytes::new();
    for x in b {
        v.push(*x);
    }
    v
}

/// FfiFuture → 测试异步桥（等价 core await_ffi 的 poll 轮询）。
async fn drive(fut: &mut FfiFuture) -> Result<Vec<u8>, String> {
    // 以真实墙钟时间为界轮询（同 oj-es 的 drive）：固定 10w 次 yield_now 在 CI
    // 负载/优化下会在插件 rt 的任务完成前耗尽预算，误报 "ffi drive timeout"。
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match (fut.poll)(fut.state) {
            0 => {
                if std::time::Instant::now() >= deadline {
                    (fut.free)(fut.state); // 超时也要释放 state（防 FfiTask 泄漏）
                    fut.state = std::ptr::null_mut();
                    return Err("ffi drive timeout".into());
                }
                tokio::time::sleep(std::time::Duration::from_micros(100)).await;
            }
            code => {
                let r = (fut.take)(fut.state);
                (fut.free)(fut.state);
                fut.state = std::ptr::null_mut();
                return match (code, std::result::Result::from(r)) {
                    (1, Ok(b)) => Ok(b.iter().copied().collect()),
                    (_, Err(e)) => Err(e[..].to_string()),
                    _ => Err("ffi drive timeout".into()),
                };
            }
        }
    }
}
