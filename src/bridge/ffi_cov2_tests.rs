use super::*;
use crate::bridge::blob::{BlobBackend, BlobServed};
use crate::bridge::blob_meta::{Cursor, ListOpts, RawNext};
use crate::bridge::bus::{BusPayload, EventBroker};
use crate::bridge::es::EsBackend;
use crate::bridge::kv::KVStore;
use oj_plugin_ffi::{
    BlobBackendVtable, EsBackendVtable, EventBrokerVtable, FfiFuture, KVStoreVtable, RBytes,
    ROption, RString, ready_err, ready_ok,
};
use serde_json::json;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

static B_COPY_FAIL: AtomicUsize = AtomicUsize::new(0);
static B_MOVE_FAIL: AtomicUsize = AtomicUsize::new(0);
static B_RR_FAIL: AtomicUsize = AtomicUsize::new(0);
static B_LIST_MODE: AtomicUsize = AtomicUsize::new(0);
static KV_BAD: AtomicUsize = AtomicUsize::new(0);
static CLOSED: AtomicUsize = AtomicUsize::new(0);

extern "C" fn b_conn(_n: RString, _c: RString) -> FfiFuture {
    ready_ok(b"{\"handle\":1}".to_vec())
}
extern "C" fn b_put(_h: u64, _k: RString, _b: RBytes, _ct: RString) -> FfiFuture {
    ready_ok(b"{}".to_vec())
}
extern "C" fn b_get(_h: u64, k: RString) -> FfiFuture {
    if k[..].starts_with("missing") {
        ready_err("blob:notfound: gone")
    } else {
        ready_ok(b"hello world".to_vec())
    }
}
extern "C" fn b_del(_h: u64, _k: RString) -> FfiFuture {
    ready_ok(b"{}".to_vec())
}
extern "C" fn b_url(_h: u64, _k: RString) -> FfiFuture {
    ready_ok(b"https://cdn.example/obj".to_vec())
}
extern "C" fn b_uurl(_h: u64, _k: RString, _op: RString) -> FfiFuture {
    ready_ok(br#"{"url":"https://u"}"#.to_vec())
}
extern "C" fn b_ct(_h: u64, k: RString) -> FfiFuture {
    if &k[..] == "empty" {
        ready_ok(Vec::new())
    } else {
        ready_ok(b"text/plain".to_vec())
    }
}
extern "C" fn b_close(_h: u64) {
    CLOSED.fetch_add(1, Ordering::SeqCst);
}
extern "C" fn b_ps_open(_h: u64, k: RString, _ct: RString) -> FfiFuture {
    if &k[..] == "bad" {
        ready_ok(b"{}".to_vec())
    } else {
        ready_ok(br#"{"upload_id":55}"#.to_vec())
    }
}
extern "C" fn b_ps_chunk(_h: u64, _u: u64, _b: RBytes) -> FfiFuture {
    ready_ok(b"{}".to_vec())
}
extern "C" fn b_ps_fin(_h: u64, _u: u64) -> FfiFuture {
    ready_ok(b"{}".to_vec())
}
extern "C" fn b_ps_abort(_h: u64, _u: u64) -> FfiFuture {
    ready_ok(b"{}".to_vec())
}
extern "C" fn b_copy(_h: u64, _s: RString, _d: RString) -> FfiFuture {
    if B_COPY_FAIL.load(Ordering::SeqCst) != 0 {
        ready_err("blob:not_supported: copy")
    } else {
        ready_ok(b"".to_vec())
    }
}
extern "C" fn b_move(_h: u64, _s: RString, _d: RString) -> FfiFuture {
    if B_MOVE_FAIL.load(Ordering::SeqCst) != 0 {
        ready_err("move-fail")
    } else {
        ready_ok(b"".to_vec())
    }
}
extern "C" fn b_rr(_h: u64, _k: RString, _o: u64, _l: u64) -> FfiFuture {
    if B_RR_FAIL.load(Ordering::SeqCst) != 0 {
        ready_err("rr-fail")
    } else {
        ready_ok(b"abc".to_vec())
    }
}
extern "C" fn b_list(_h: u64, _op: RString) -> FfiFuture {
    match B_LIST_MODE.load(Ordering::SeqCst) {
        1 => ready_ok(br#"{"objects":[],"prefixes":[],"next":{"kind":"k","key":"a"},"isTruncated":false}"#.to_vec()),
        2 => ready_ok(br#"{"objects":[],"isTruncated":false}"#.to_vec()),
        3 => ready_ok(br#"{"objects":[],"next":{"kind":"","key":"a"}}"#.to_vec()),
        _ => ready_ok(br#"{"objects":[{"key":"a"}],"prefixes":["p/"],"next":{"s3":"tok1"},"isTruncated":true}"#.to_vec()),
    }
}
extern "C" fn b_json2(_h: u64, _op: RString) -> FfiFuture {
    ready_ok(br#"{"ok":true}"#.to_vec())
}
extern "C" fn b_json3(_h: u64, _k: RString, _op: RString) -> FfiFuture {
    ready_ok(br#"{"ok":true}"#.to_vec())
}

static BVT: BlobBackendVtable = BlobBackendVtable {
    connect: b_conn,
    put: b_put,
    get: b_get,
    del: b_del,
    url: b_url,
    upload_url: b_uurl,
    content_type: b_ct,
    close: b_close,
    put_stream_open: b_ps_open,
    put_stream_chunk: b_ps_chunk,
    put_stream_finish: b_ps_fin,
    put_stream_abort: b_ps_abort,
    copy: b_copy,
    move_to: b_move,
    read_range: b_rr,
    list: b_list,
    buckets: b_json2,
    bucket_info: b_json2,
    metadata: b_json3,
    versions: b_json3,
    url_ex: b_json3,
};

extern "C" fn e_search(_h: u64, _i: RString, _b: RString) -> FfiFuture {
    ready_ok(br#"{"hits":[]}"#.to_vec())
}
extern "C" fn e_index(_h: u64, _i: RString, _id: RString, _b: RString) -> FfiFuture {
    ready_ok(br#"{"ok":1}"#.to_vec())
}
extern "C" fn e_del(_h: u64, _i: RString, _id: RString) -> FfiFuture {
    ready_ok(br#"{"deleted":1}"#.to_vec())
}
extern "C" fn e_close(_h: u64) {}
static ES_VT: EsBackendVtable = EsBackendVtable {
    search: e_search,
    index_doc: e_index,
    delete_doc: e_del,
    close: e_close,
};

extern "C" fn k_conn(_c: RString) -> FfiFuture {
    ready_ok(b"{\"handle\":1}".to_vec())
}
extern "C" fn k_get(_h: u64, _k: RString) -> FfiFuture {
    ready_ok(Vec::new())
}
extern "C" fn k_set(_h: u64, _k: RString, _v: RString) -> FfiFuture {
    ready_ok(b"true".to_vec())
}
extern "C" fn k_del(_h: u64, _k: RString) -> FfiFuture {
    ready_ok(b"true".to_vec())
}
extern "C" fn k_exp(_h: u64, _k: RString, _t: u64) -> FfiFuture {
    ready_ok(b"true".to_vec())
}
extern "C" fn k_incr(_h: u64, _k: RString) -> FfiFuture {
    ready_ok(b"1".to_vec())
}
extern "C" fn k_cas(
    _h: u64,
    _k: RString,
    _e: ROption<RString>,
    _v: ROption<RString>,
    _t: u64,
) -> FfiFuture {
    if KV_BAD.load(Ordering::SeqCst) != 0 {
        ready_ok(b"not-json".to_vec())
    } else {
        ready_ok(b"true".to_vec())
    }
}
extern "C" fn k_setnx(_h: u64, _k: RString, _v: RString, _t: u64) -> FfiFuture {
    if KV_BAD.load(Ordering::SeqCst) != 0 {
        ready_err("kv-setnx-down")
    } else {
        ready_ok(b"false".to_vec())
    }
}
extern "C" fn k_getset(_h: u64, _k: RString, _v: RString, _t: u64) -> FfiFuture {
    ready_ok(b"\"old\"".to_vec())
}
extern "C" fn k_close(_h: u64) {}
static KV_VT: KVStoreVtable = KVStoreVtable {
    connect: k_conn,
    get: k_get,
    set: k_set,
    del: k_del,
    expire: k_exp,
    incr: k_incr,
    cas: k_cas,
    setnx: k_setnx,
    get_set: k_getset,
    close: k_close,
};

extern "C" fn ev_conn(_c: RString) -> FfiFuture {
    ready_ok(b"{\"handle\":1}".to_vec())
}
extern "C" fn ev_pub(_h: u64, _t: RString, _d: RBytes) -> FfiFuture {
    ready_ok(b"{}".to_vec())
}
extern "C" fn ev_sub(_h: u64, _t: RString, _g: RString) -> FfiFuture {
    ready_ok(b"{}".to_vec())
}
extern "C" fn ev_close(_h: u64) {
    CLOSED.fetch_add(1, Ordering::SeqCst);
}
static EV_VT: EventBrokerVtable = EventBrokerVtable {
    connect: ev_conn,
    publish: ev_pub,
    subscribe: ev_sub,
    close: ev_close,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blob_ffi_all_methods_and_fallbacks() {
    assert!(plugin_file_name("foo").contains("foo"));
    assert!(is_plugin_file(Path::new(if cfg!(target_os = "macos") {
        "libfoo.dylib"
    } else {
        "libfoo.so"
    })));
    assert!(!triple().is_empty());
    assert_eq!(
        ffi_err("ctx", "blob:auth: denied").to_string(),
        "blob:auth: denied"
    );
    assert!(ffi_err("ctx", "plain").to_string().starts_with("ffi ctx:"));
    assert_eq!(slice_range(b"hello", 99, 3), b"".to_vec());

    let b = FfiBlobBackend::new(7, &BVT);
    b.put("k", b"v", Some("text/plain")).await.unwrap();
    b.put("k", b"v", None).await.unwrap();
    assert_eq!(b.get("k").await.unwrap(), b"hello world".to_vec());
    assert!(b.get("missing-1").await.is_err());
    b.del("k").await.unwrap();
    assert_eq!(b.url("k").await.unwrap(), "https://cdn.example/obj");
    assert_eq!(b.upload_url("k", "PUT").await.unwrap()["url"], "https://u");
    assert_eq!(
        b.content_type("k").await.unwrap(),
        Some("text/plain".to_string())
    );
    assert_eq!(b.content_type("empty").await.unwrap(), None);
    assert!(matches!(
        b.serve("k").await.unwrap(),
        BlobServed::Redirect(_)
    ));
    assert_eq!(b.put_stream_open("k", None).await.unwrap(), 55);
    assert!(b.put_stream_open("bad", None).await.is_err());
    b.put_stream_chunk(55, b"ab").await.unwrap();
    b.put_stream_finish(55).await.unwrap();
    b.put_stream_abort(55).await.unwrap();

    B_COPY_FAIL.store(0, Ordering::SeqCst);
    b.copy("a", "b").await.unwrap();
    B_COPY_FAIL.store(1, Ordering::SeqCst);
    b.copy("a", "b").await.unwrap();
    assert!(b.copy("missing-x", "b").await.is_err());

    B_MOVE_FAIL.store(0, Ordering::SeqCst);
    b.move_to("a", "b").await.unwrap();
    B_MOVE_FAIL.store(1, Ordering::SeqCst);
    B_COPY_FAIL.store(0, Ordering::SeqCst);
    b.move_to("a", "b").await.unwrap();
    B_COPY_FAIL.store(1, Ordering::SeqCst);
    assert!(b.move_to("missing-m", "b").await.is_err());
    B_MOVE_FAIL.store(0, Ordering::SeqCst);
    B_COPY_FAIL.store(0, Ordering::SeqCst);

    assert_eq!(b.read_range("k", 0, 3).await.unwrap(), b"abc".to_vec());
    B_RR_FAIL.store(1, Ordering::SeqCst);
    assert_eq!(b.read_range("k", 2, 3).await.unwrap(), b"llo".to_vec());
    assert_eq!(b.read_range("k", 999, 5).await.unwrap(), b"".to_vec());
    assert!(b.read_range("missing-r", 0, 3).await.is_err());
    B_RR_FAIL.store(0, Ordering::SeqCst);

    assert!(b.multipart_supported());
    for cursor in [
        None,
        Some(Cursor::S3 {
            token: "tok".into(),
        }),
        Some(Cursor::Local { after: None }),
        Some(Cursor::Local {
            after: Some(('k', "a".into())),
        }),
    ] {
        let opts = ListOpts {
            prefix: "p".into(),
            delimiter: "".into(),
            max_keys: 5,
            cursor,
            include_versions: false,
        };
        B_LIST_MODE.store(0, Ordering::SeqCst);
        let pg = b.list(&opts).await.unwrap();
        assert!(pg.is_truncated && matches!(pg.raw_next, Some(RawNext::S3 { .. })));
        B_LIST_MODE.store(1, Ordering::SeqCst);
        assert!(matches!(
            b.list(&opts).await.unwrap().raw_next,
            Some(RawNext::Local { .. })
        ));
    }
    B_LIST_MODE.store(2, Ordering::SeqCst);
    let opts = ListOpts {
        prefix: "".into(),
        delimiter: "".into(),
        max_keys: 5,
        cursor: None,
        include_versions: false,
    };
    assert!(b.list(&opts).await.unwrap().raw_next.is_none());
    B_LIST_MODE.store(3, Ordering::SeqCst);
    assert!(b.list(&opts).await.unwrap().raw_next.is_none());
    B_LIST_MODE.store(0, Ordering::SeqCst);

    assert!(b.buckets().await.is_ok());
    assert!(b.bucket_info("bk").await.is_ok());
    assert!(b.metadata("k").await.is_ok());
    assert!(b.versions("k").await.is_ok());
    assert!(b.url_ex("k", &json!({})).await.is_ok());
    drop(b);
    assert!(CLOSED.load(Ordering::SeqCst) >= 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn es_kv_bus_ffi_forwards_and_local_publish() {
    let es = FfiEsBackend::new(0, &ES_VT);
    assert!(es.search("idx", json!({"q":1})).await.is_ok());
    assert!(es.index_doc("idx", "1", json!({"a":1})).await.is_ok());
    assert!(es.delete_doc("idx", "1").await.is_ok());
    drop(es);

    let kv = FfiKVStore::new(9, &KV_VT);
    KV_BAD.store(0, Ordering::SeqCst);
    assert!(kv.cas("k", Some("old"), Some("new"), None).await.unwrap());
    assert!(
        !kv.setnx("k", "v", Some(std::time::Duration::from_secs(2)))
            .await
            .unwrap()
    );
    KV_BAD.store(1, Ordering::SeqCst);
    assert!(kv.cas("k", None, None, None).await.is_err());
    assert!(kv.setnx("k", "v", None).await.is_err());
    KV_BAD.store(0, Ordering::SeqCst);
    drop(kv);

    let broker = FfiEventBroker::new("kafka", 3, &EV_VT);
    assert_eq!(broker.kind(), "kafka");
    assert_eq!(
        broker.publish_local("cov_topic_none", &BusPayload::Json(json!({"x":1}))),
        0
    );
    assert_eq!(
        broker.publish_local("cov_topic_none", &BusPayload::Bytes(vec![1, 2])),
        0
    );
    drop(broker);
}
