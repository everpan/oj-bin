//! FfiBlobBackend ABI 14 能力面单测（fake BlobBackendVtable，无 cdylib/网络）：
//! 覆盖 list/buckets/bucket_info/metadata/versions/url_ex 成功与 decode/FFI 错误臂。

use oj_plugin_ffi::{BlobBackendVtable, FfiFuture, RBytes, RString, ready_err, ready_ok};
use serde_json::{Value, json};

use super::blob::BlobBackend;
use super::ffi::FfiBlobBackend;

fn ok(s: Value) -> FfiFuture {
    ready_ok(s.to_string().into_bytes())
}

fn fake_vt() -> &'static BlobBackendVtable {
    extern "C" fn connect(_: RString, _: RString) -> FfiFuture {
        ready_ok(json!({"handle": 1}).to_string().into_bytes())
    }
    extern "C" fn put(_: u64, _: RString, _: RBytes, _: RString) -> FfiFuture {
        ready_ok(Vec::new())
    }
    extern "C" fn get(_: u64, _: RString) -> FfiFuture {
        ready_ok(b"payload".to_vec())
    }
    extern "C" fn del(_: u64, _: RString) -> FfiFuture {
        ready_ok(Vec::new())
    }
    extern "C" fn url(_: u64, _: RString) -> FfiFuture {
        ready_ok(b"http://localhost/x".to_vec())
    }
    extern "C" fn upload_url(_: u64, _: RString, _: RString) -> FfiFuture {
        ok(json!({"url": "http://localhost/up"}))
    }
    extern "C" fn content_type(_: u64, _: RString) -> FfiFuture {
        ready_ok(b"text/plain".to_vec())
    }
    extern "C" fn close(_: u64) {}
    extern "C" fn put_stream_open(_: u64, _: RString, _: RString) -> FfiFuture {
        ok(json!({"upload_id": 7}))
    }
    extern "C" fn put_stream_chunk(_: u64, _: u64, _: RBytes) -> FfiFuture {
        ready_ok(Vec::new())
    }
    extern "C" fn put_stream_finish(_: u64, _: u64) -> FfiFuture {
        ready_ok(Vec::new())
    }
    extern "C" fn put_stream_abort(_: u64, _: u64) -> FfiFuture {
        ready_ok(Vec::new())
    }
    extern "C" fn copy(_: u64, _: RString, _: RString) -> FfiFuture {
        ready_ok(Vec::new())
    }
    extern "C" fn move_to(_: u64, _: RString, _: RString) -> FfiFuture {
        ready_ok(Vec::new())
    }
    extern "C" fn read_range(_: u64, _: RString, _: u64, _: u64) -> FfiFuture {
        ready_ok(b"pay".to_vec())
    }
    extern "C" fn list(_: u64, _: RString) -> FfiFuture {
        ok(json!({
            "objects": [{"key": "a.txt", "size": 3}],
            "prefixes": ["dir/"],
            "next": {"s3": "token-1"},
            "isTruncated": true,
        }))
    }
    extern "C" fn buckets(_: u64, _: RString) -> FfiFuture {
        ok(json!([{"name": "bucket-a"}]))
    }
    extern "C" fn bucket_info(_: u64, _: RString) -> FfiFuture {
        ok(json!({"versioning": "Enabled"}))
    }
    extern "C" fn metadata(_: u64, _: RString, _: RString) -> FfiFuture {
        ok(json!({"size": 3}))
    }
    extern "C" fn versions(_: u64, _: RString, _: RString) -> FfiFuture {
        ok(json!([{"versionId": "v1", "isLatest": true}]))
    }
    extern "C" fn url_ex(_: u64, _: RString, _: RString) -> FfiFuture {
        ok(json!({"url": "http://localhost/ex"}))
    }
    Box::leak(Box::new(BlobBackendVtable {
        connect,
        put,
        get,
        del,
        url,
        upload_url,
        content_type,
        close,
        put_stream_open,
        put_stream_chunk,
        put_stream_finish,
        put_stream_abort,
        copy,
        move_to,
        read_range,
        list,
        buckets,
        bucket_info,
        metadata,
        versions,
        url_ex,
    }))
}

fn fake_err_vt() -> &'static BlobBackendVtable {
    extern "C" fn connect(_: RString, _: RString) -> FfiFuture {
        ready_err("connect")
    }
    extern "C" fn put(_: u64, _: RString, _: RBytes, _: RString) -> FfiFuture {
        ready_err("put")
    }
    extern "C" fn get(_: u64, _: RString) -> FfiFuture {
        ready_err("get")
    }
    extern "C" fn del(_: u64, _: RString) -> FfiFuture {
        ready_err("del")
    }
    extern "C" fn url(_: u64, _: RString) -> FfiFuture {
        ready_err("url")
    }
    extern "C" fn upload_url(_: u64, _: RString, _: RString) -> FfiFuture {
        ready_err("upload_url")
    }
    extern "C" fn content_type(_: u64, _: RString) -> FfiFuture {
        ready_err("content_type")
    }
    extern "C" fn close(_: u64) {}
    extern "C" fn put_stream_open(_: u64, _: RString, _: RString) -> FfiFuture {
        ready_err("open")
    }
    extern "C" fn put_stream_chunk(_: u64, _: u64, _: RBytes) -> FfiFuture {
        ready_err("chunk")
    }
    extern "C" fn put_stream_finish(_: u64, _: u64) -> FfiFuture {
        ready_err("finish")
    }
    extern "C" fn put_stream_abort(_: u64, _: u64) -> FfiFuture {
        ready_err("abort")
    }
    extern "C" fn copy(_: u64, _: RString, _: RString) -> FfiFuture {
        ready_err("copy")
    }
    extern "C" fn move_to(_: u64, _: RString, _: RString) -> FfiFuture {
        ready_err("move_to")
    }
    extern "C" fn read_range(_: u64, _: RString, _: u64, _: u64) -> FfiFuture {
        ready_err("range")
    }
    extern "C" fn list(_: u64, _: RString) -> FfiFuture {
        ready_ok(b"not-json".to_vec())
    }
    extern "C" fn buckets(_: u64, _: RString) -> FfiFuture {
        ready_ok(b"not-json".to_vec())
    }
    extern "C" fn bucket_info(_: u64, _: RString) -> FfiFuture {
        ready_ok(b"not-json".to_vec())
    }
    extern "C" fn metadata(_: u64, _: RString, _: RString) -> FfiFuture {
        ready_ok(b"not-json".to_vec())
    }
    extern "C" fn versions(_: u64, _: RString, _: RString) -> FfiFuture {
        ready_ok(b"not-json".to_vec())
    }
    extern "C" fn url_ex(_: u64, _: RString, _: RString) -> FfiFuture {
        ready_ok(b"not-json".to_vec())
    }
    Box::leak(Box::new(BlobBackendVtable {
        connect,
        put,
        get,
        del,
        url,
        upload_url,
        content_type,
        close,
        put_stream_open,
        put_stream_chunk,
        put_stream_finish,
        put_stream_abort,
        copy,
        move_to,
        read_range,
        list,
        buckets,
        bucket_info,
        metadata,
        versions,
        url_ex,
    }))
}

#[tokio::test(flavor = "current_thread")]
async fn ffi_blob_backend_abi14_capability_surface() {
    let b = FfiBlobBackend::new(1, fake_vt());
    let page = b
        .list(&super::blob_meta::ListOpts {
            prefix: String::new(),
            delimiter: String::new(),
            max_keys: 10,
            cursor: None,
            include_versions: false,
        })
        .await
        .unwrap();
    assert_eq!(page.objects.len(), 1);
    assert_eq!(page.prefixes, vec!["dir/"]);
    assert!(page.is_truncated);
    assert!(matches!(
        page.raw_next,
        Some(super::blob_meta::RawNext::S3 { .. })
    ));
    assert_eq!(b.buckets().await.unwrap(), json!([{"name": "bucket-a"}]));
    assert_eq!(
        b.bucket_info("bucket-a").await.unwrap(),
        json!({"versioning": "Enabled"})
    );
    assert_eq!(b.metadata("a.txt").await.unwrap(), json!({"size": 3}));
    assert_eq!(
        b.versions("a.txt").await.unwrap(),
        json!([{"versionId": "v1", "isLatest": true}])
    );
    assert_eq!(
        b.url_ex("a.txt", &json!({})).await.unwrap(),
        json!({"url": "http://localhost/ex"})
    );
    assert_eq!(b.get("a.txt").await.unwrap(), b"payload".to_vec());
    assert_eq!(b.read_range("a.txt", 0, 3).await.unwrap(), b"pay".to_vec());
    assert_eq!(
        b.content_type("a.txt").await.unwrap(),
        Some("text/plain".into())
    );
    assert_eq!(b.url("a.txt").await.unwrap(), "http://localhost/x");
}

#[tokio::test(flavor = "current_thread")]
async fn ffi_blob_backend_abi14_decode_error_arms() {
    // 不合法 JSON：每条能力面均返回结构化 decode 错误而非 panic。
    let b = FfiBlobBackend::new(1, fake_err_vt());
    assert!(
        b.list(&super::blob_meta::ListOpts {
            prefix: String::new(),
            delimiter: String::new(),
            max_keys: 10,
            cursor: None,
            include_versions: false
        })
        .await
        .is_err()
    );
    assert!(b.buckets().await.is_err());
    assert!(b.bucket_info("x").await.is_err());
    assert!(b.metadata("x").await.is_err());
    assert!(b.versions("x").await.is_err());
    assert!(b.url_ex("x", &json!({})).await.is_err());
    assert!(b.get("x").await.is_err());
}

/// decode_list_page 的 Local 游标 / 缺省字段 / 非法 JSON 分支经 FfiBlobBackend::list 间接触达。
#[tokio::test(flavor = "current_thread")]
async fn ffi_blob_list_decode_variants() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static VARIANT: AtomicUsize = AtomicUsize::new(0);
    extern "C" fn variant_list(_: u64, _: RString) -> FfiFuture {
        match VARIANT.fetch_add(1, Ordering::SeqCst) % 3 {
            0 => ready_ok(
                br#"{"objects":[{"key":"k"}],"prefixes":["p/",42],"next":{"kind":"o","key":"k"},"isTruncated":true}"#.to_vec(),
            ),
            1 => ready_ok(b"{}".to_vec()),
            _ => ready_ok(b"bad".to_vec()),
        }
    }
    let mut vt = unsafe { std::ptr::read(fake_vt()) };
    vt.list = variant_list;
    let vt: &'static BlobBackendVtable = Box::leak(Box::new(vt));
    let b = FfiBlobBackend::new(1, vt);
    let p = b
        .list(&super::blob_meta::ListOpts {
            prefix: String::new(),
            delimiter: String::new(),
            max_keys: 10,
            cursor: None,
            include_versions: false,
        })
        .await
        .unwrap();
    assert_eq!(p.objects.len(), 1);
    assert_eq!(p.prefixes, vec!["p/"]);
    assert!(matches!(
        p.raw_next,
        Some(super::blob_meta::RawNext::Local { .. })
    ));
    assert!(p.is_truncated);
    let p = b
        .list(&super::blob_meta::ListOpts {
            prefix: String::new(),
            delimiter: String::new(),
            max_keys: 10,
            cursor: None,
            include_versions: false,
        })
        .await
        .unwrap();
    assert!(p.raw_next.is_none());
    assert!(!p.is_truncated);
    assert!(
        b.list(&super::blob_meta::ListOpts {
            prefix: String::new(),
            delimiter: String::new(),
            max_keys: 10,
            cursor: None,
            include_versions: false
        })
        .await
        .is_err()
    );
}
