use super::*;
use crate::bridge::blob::BlobBackend;
use crate::bridge::blob_meta::ListOpts;
use crate::bridge::es::EsBackend;
use crate::bridge::kv::KVStore;
use oj_plugin_ffi::{
    BlobBackendVtable, EsBackendVtable, FfiFuture, KVStoreVtable, RBytes, ROption, RString,
    ready_err, ready_ok,
};
use std::sync::atomic::{AtomicUsize, Ordering};

static MODE: AtomicUsize = AtomicUsize::new(0);

fn fut() -> FfiFuture {
    match MODE.load(Ordering::SeqCst) {
        0 => ready_err("net-down"),
        1 => ready_ok(b"not-json".to_vec()),
        _ => ready_ok(b"{}".to_vec()),
    }
}
extern "C" fn b_conn(_n: RString, _c: RString) -> FfiFuture {
    ready_ok(b"{\"handle\":1}".to_vec())
}
extern "C" fn b_put(_h: u64, _k: RString, _b: RBytes, _ct: RString) -> FfiFuture {
    fut()
}
extern "C" fn b_get(_h: u64, _k: RString) -> FfiFuture {
    fut()
}
extern "C" fn b_del(_h: u64, _k: RString) -> FfiFuture {
    fut()
}
extern "C" fn b_url(_h: u64, _k: RString) -> FfiFuture {
    fut()
}
extern "C" fn b_uurl(_h: u64, _k: RString, _op: RString) -> FfiFuture {
    fut()
}
extern "C" fn b_ct(_h: u64, _k: RString) -> FfiFuture {
    fut()
}
extern "C" fn b_close(_h: u64) {}
extern "C" fn b_pso(_h: u64, _k: RString, _ct: RString) -> FfiFuture {
    fut()
}
extern "C" fn b_psc(_h: u64, _u: u64, _b: RBytes) -> FfiFuture {
    fut()
}
extern "C" fn b_psf(_h: u64, _u: u64) -> FfiFuture {
    fut()
}
extern "C" fn b_psa(_h: u64, _u: u64) -> FfiFuture {
    fut()
}
extern "C" fn b_cp(_h: u64, _s: RString, _d: RString) -> FfiFuture {
    fut()
}
extern "C" fn b_mv(_h: u64, _s: RString, _d: RString) -> FfiFuture {
    fut()
}
extern "C" fn b_rr(_h: u64, _k: RString, _o: u64, _l: u64) -> FfiFuture {
    fut()
}
extern "C" fn b_l2(_h: u64, _o: RString) -> FfiFuture {
    fut()
}
extern "C" fn b_l3(_h: u64, _k: RString, _o: RString) -> FfiFuture {
    fut()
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
    put_stream_open: b_pso,
    put_stream_chunk: b_psc,
    put_stream_finish: b_psf,
    put_stream_abort: b_psa,
    copy: b_cp,
    move_to: b_mv,
    read_range: b_rr,
    list: b_l2,
    buckets: b_l2,
    bucket_info: b_l2,
    metadata: b_l3,
    versions: b_l3,
    url_ex: b_l3,
};

extern "C" fn e_s(_h: u64, _i: RString, _b: RString) -> FfiFuture {
    fut()
}
extern "C" fn e_i(_h: u64, _i: RString, _id: RString, _b: RString) -> FfiFuture {
    fut()
}
extern "C" fn e_d(_h: u64, _i: RString, _id: RString) -> FfiFuture {
    fut()
}
extern "C" fn e_c(_h: u64) {}
static ESVT: EsBackendVtable = EsBackendVtable {
    search: e_s,
    index_doc: e_i,
    delete_doc: e_d,
    close: e_c,
};

extern "C" fn k_conn(_c: RString) -> FfiFuture {
    ready_ok(b"{\"handle\":1}".to_vec())
}
extern "C" fn k_get(_h: u64, _k: RString) -> FfiFuture {
    fut()
}
extern "C" fn k_set(_h: u64, _k: RString, _v: RString) -> FfiFuture {
    fut()
}
extern "C" fn k_del(_h: u64, _k: RString) -> FfiFuture {
    fut()
}
extern "C" fn k_exp(_h: u64, _k: RString, _t: u64) -> FfiFuture {
    fut()
}
extern "C" fn k_inc(_h: u64, _k: RString) -> FfiFuture {
    fut()
}
extern "C" fn k_cas(
    _h: u64,
    _k: RString,
    _e: ROption<RString>,
    _v: ROption<RString>,
    _t: u64,
) -> FfiFuture {
    fut()
}
extern "C" fn k_snx(_h: u64, _k: RString, _v: RString, _t: u64) -> FfiFuture {
    fut()
}
extern "C" fn k_gs(_h: u64, _k: RString, _v: RString, _t: u64) -> FfiFuture {
    fut()
}
extern "C" fn k_close(_h: u64) {}
static KVT: KVStoreVtable = KVStoreVtable {
    connect: k_conn,
    get: k_get,
    set: k_set,
    del: k_del,
    expire: k_exp,
    incr: k_inc,
    cas: k_cas,
    setnx: k_snx,
    get_set: k_gs,
    close: k_close,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ffi_blob_kv_es_err_and_decode_map_err_closures() {
    let b = FfiBlobBackend::new(1, &BVT);
    let opts = ListOpts {
        prefix: String::new(),
        delimiter: String::new(),
        max_keys: 10,
        cursor: None,
        include_versions: false,
    };
    MODE.store(0, Ordering::SeqCst);
    assert!(b.upload_url("k", "PUT").await.is_err());
    assert!(b.content_type("k").await.is_err());
    assert!(b.url("k").await.is_err());
    assert!(b.put_stream_open("k", None).await.is_err());
    assert!(b.put_stream_chunk(1, b"x").await.is_err());
    assert!(b.put_stream_finish(1).await.is_err());
    assert!(b.put_stream_abort(1).await.is_err());
    assert!(b.list(&opts).await.is_err());
    assert!(b.buckets().await.is_err());
    assert!(b.bucket_info("b").await.is_err());
    assert!(b.metadata("k").await.is_err());
    assert!(b.versions("k").await.is_err());
    assert!(b.url_ex("k", &serde_json::json!({})).await.is_err());

    MODE.store(1, Ordering::SeqCst);
    assert!(b.upload_url("k", "PUT").await.is_err());
    assert!(b.put_stream_open("k", None).await.is_err());
    assert!(b.list(&opts).await.is_err());
    assert!(b.buckets().await.is_err());
    assert!(b.bucket_info("b").await.is_err());
    assert!(b.metadata("k").await.is_err());
    assert!(b.versions("k").await.is_err());
    assert!(b.url_ex("k", &serde_json::json!({})).await.is_err());

    let es = FfiEsBackend::new(1, &ESVT);
    MODE.store(0, Ordering::SeqCst);
    assert!(es.search("i", serde_json::json!({})).await.is_err());
    assert!(es.index_doc("i", "1", serde_json::json!({})).await.is_err());
    assert!(es.delete_doc("i", "1").await.is_err());
    MODE.store(1, Ordering::SeqCst);
    assert!(es.search("i", serde_json::json!({})).await.is_err());

    let kv = FfiKVStore::new(1, &KVT);
    MODE.store(0, Ordering::SeqCst);
    assert!(kv.get("k").await.is_err());
    assert!(kv.set("k", "v").await.is_err());
    assert!(kv.del("k").await.is_err());
    assert!(
        kv.expire("k", std::time::Duration::from_secs(1))
            .await
            .is_err()
    );
    assert!(kv.incr("k").await.is_err());
    assert!(kv.cas("k", None, Some("v"), None).await.is_err());
    assert!(kv.setnx("k", "v", None).await.is_err());
    assert!(kv.getset("k", "v", None).await.is_err());
    MODE.store(1, Ordering::SeqCst);
    assert!(kv.cas("k", None, Some("v"), None).await.is_err());
    assert!(kv.setnx("k", "v", None).await.is_err());
    assert!(kv.getset("k", "v", None).await.is_err());
    MODE.store(2, Ordering::SeqCst);
    assert!(b.put_stream_open("k", None).await.is_err());
}
