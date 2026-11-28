//! blob_dynamic 单测：注册表语义（REQ-A 验收单 L1 化）+ SSRF 底线 + ping 分类。

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use async_trait::async_trait;

use super::{BlobDynamicCfg, BlobDynamicRegistry, DynamicBlobFactory};
use crate::bridge::BridgeResult;
use crate::bridge::blob::BlobBackend;

/// 内存 stub 后端（记录 del 调用；get 可注入错误类别）。
struct StubBackend {
    errors: &'static str,
    calls: AtomicUsize,
}

#[async_trait]
impl BlobBackend for StubBackend {
    async fn put(&self, _key: &str, _bytes: &[u8], _ct: Option<&str>) -> BridgeResult<()> {
        Ok(())
    }
    async fn get(&self, _key: &str) -> BridgeResult<Vec<u8>> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.errors.is_empty() {
            Ok(b"stub".to_vec())
        } else {
            Err(self.errors.to_string().into())
        }
    }
    async fn del(&self, _key: &str) -> BridgeResult<()> {
        Ok(())
    }
    async fn url(&self, _key: &str) -> BridgeResult<String> {
        Ok("stub://x".into())
    }
    async fn upload_url(&self, _key: &str, _op: &str) -> BridgeResult<serde_json::Value> {
        Err("no presign".into())
    }
    async fn content_type(&self, _key: &str) -> BridgeResult<Option<String>> {
        Ok(None)
    }
    async fn serve(&self, _key: &str) -> BridgeResult<crate::bridge::blob::BlobServed> {
        Ok(crate::bridge::blob::BlobServed::Bytes(
            b"stub".to_vec(),
            None,
        ))
    }
}

struct StubFactory;

#[async_trait]
impl DynamicBlobFactory for StubFactory {
    async fn connect(&self, _name: &str, _cfg: &str) -> BridgeResult<Arc<dyn BlobBackend>> {
        Ok(Arc::new(StubBackend {
            errors: "",
            calls: AtomicUsize::new(0),
        }))
    }
}

fn reg() -> Arc<BlobDynamicRegistry> {
    Arc::new(BlobDynamicRegistry::new(
        Some(Arc::new(StubFactory)),
        BlobDynamicCfg {
            allow: true,
            max_per_tenant: 2,
            deny_private: false,
        },
    ))
}

#[tokio::test(flavor = "current_thread")]
async fn register_replace_unregister_quotas() {
    let r = reg();
    let mk = || {
        Arc::new(StubBackend {
            errors: "",
            calls: AtomicUsize::new(0),
        }) as Arc<dyn BlobBackend>
    };
    // 注册 + 解析。
    let seq1 = r.register(Some("tA"), "b1", mk(), "s3", "bucket").unwrap();
    assert!(r.get(Some("tA"), "b1").is_some());
    // 租户隔离（REQ-A 验收 3）：tB 不可见 tA 的后端。
    assert!(r.get(Some("tB"), "b1").is_none());
    assert!(r.get(None, "b1").is_none());
    // 替换 = 同名再注册（last-writer-wins，seq 单调）。
    let seq2 = r.register(Some("tA"), "b1", mk(), "s3", "bucket").unwrap();
    assert!(seq2 > seq1, "seq must be monotonic ({seq1} -> {seq2})");
    // 配额：tA 已 2 条（b1 + b2）→ 第 3 条 quota_exceeded；tB 不受 tA 挤占。
    r.register(Some("tA"), "b2", mk(), "s3", "bucket").unwrap();
    let err = r
        .register(Some("tA"), "b3", mk(), "s3", "bucket")
        .unwrap_err();
    assert_eq!(err.0, "quota_exceeded");
    r.register(Some("tB"), "b3", mk(), "s3", "bucket").unwrap();
    // 注销：显式 not_found（评审——管理面优于幂等）。
    r.unregister(Some("tA"), "b1").unwrap();
    assert!(r.get(Some("tA"), "b1").is_none());
    let err = r.unregister(Some("tA"), "b1").unwrap_err();
    assert_eq!(err.0, "not_found");
    // 清单只含本租户，按 seq 升序。
    let rows = r.list(Some("tA"));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, "b2");
}

#[tokio::test(flavor = "current_thread")]
async fn list_registered_scope() {
    let r = reg();
    let mk = || {
        Arc::new(StubBackend {
            errors: "",
            calls: AtomicUsize::new(0),
        }) as Arc<dyn BlobBackend>
    };
    r.register(Some("tA"), "a", mk(), "s3", "ba").unwrap();
    r.register(Some("tB"), "b", mk(), "s3", "bb").unwrap();
    let rows_a = r.list(Some("tA"));
    assert_eq!(rows_a.len(), 1);
    assert_eq!(rows_a[0].0, "a");
}

#[test]
fn ssrf_endpoint_guard() {
    use super::check_endpoint;
    // 恒拒类（永不 opt-out）。
    for bad in [
        "http://localhost:9000",
        "http://127.0.0.1:9000",
        "http://[::1]:9000",
        "http://169.254.169.254/latest/meta-data/",
        "http://0.0.0.0:9000",
        "ftp://example.com",
        "http://",
    ] {
        assert!(check_endpoint(bad, false).is_err(), "{bad} must be denied");
    }
    // 非规范 IPv4 形态（inet_aton 语义）：getaddrinfo 会解析回 loopback/metadata，
    // IpAddr::parse 不认——必须过同一套恒拒规则。
    for bad in [
        "http://127.1:9000",
        "http://0x7f000001:9000",
        "http://2130706433:9000",
        "http://0177.0.0.1:9000",
        "http://0xa9fea9fe:9000", // 169.254.169.254 十六进制整串
    ] {
        assert!(check_endpoint(bad, false).is_err(), "{bad} must be denied");
    }
    // 非规范形态的 RFC1918 同样受 deny 开关管（0x0a000005 = 10.0.0.5）。
    assert!(check_endpoint("http://0x0a000005:9000", false).is_ok());
    assert!(check_endpoint("http://0x0a000005:9000", true).is_err());
    // RFC1918：默认放行（自建 MinIO），deny 开关生效。
    assert!(check_endpoint("http://192.168.65.2:9000", false).is_ok());
    assert!(check_endpoint("http://10.0.0.5:9000", true).is_err());
    // 空端点（厂商默认）与公网域名放行。
    assert!(check_endpoint("", false).is_ok());
    assert!(check_endpoint("https://s3.amazonaws.com", false).is_ok());
}

#[test]
fn ping_error_classification() {
    use super::classify_ping_error;
    assert!(classify_ping_error("blob:notfound: get: NoSuchKey").0);
    let (ok, msg) = classify_ping_error("blob:nobucket: get: NoSuchBucket");
    assert!(!ok && msg.contains("bucket"));
    let (ok, msg) = classify_ping_error("blob:auth: get: 403 Forbidden");
    assert!(!ok && msg.contains("auth"));
    let (ok, msg) = classify_ping_error("blob:net: connect refused");
    assert!(!ok && msg.contains("unreach"));
    // 无前缀（local/旧插件）→ 保守 net，detail 不透出。
    let (ok, msg) = classify_ping_error("blob get: something https://secret?key=abc");
    assert!(!ok && !msg.contains("secret"));
}

#[tokio::test(flavor = "current_thread")]
async fn envelope_shape() {
    // R11 信封形状契约（JS 面 throw .code 依赖此形状）。
    let e = super::envelope_err("not_supported", "msg".into());
    let v: serde_json::Value = serde_json::from_str(&e).unwrap();
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], "not_supported");
    let p = super::prefixed_err_envelope("blob:notfound: metadata: object 'x' not found".into());
    let v: serde_json::Value = serde_json::from_str(&p).unwrap();
    assert_eq!(v["error"]["code"], "not_found");
    assert!(v["error"]["message"].as_str().unwrap().contains("'x'"));
}
