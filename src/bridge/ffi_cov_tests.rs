use super::*;
use oj_plugin_ffi::ready_ok;
use std::sync::atomic::{AtomicU64, Ordering};

static LAST_TTL: AtomicU64 = AtomicU64::new(u64::MAX);
static KV_CLOSED: AtomicU64 = AtomicU64::new(0);

extern "C" fn k_connect(_c: RString) -> FfiFuture {
    ready_ok(b"{}".to_vec())
}
extern "C" fn k_get(_h: u64, _k: RString) -> FfiFuture {
    ready_ok(b"null".to_vec())
}
extern "C" fn k_set(_h: u64, _k: RString, _v: RString) -> FfiFuture {
    ready_ok(Vec::new())
}
extern "C" fn k_del(_h: u64, _k: RString) -> FfiFuture {
    ready_ok(Vec::new())
}
extern "C" fn k_expire(_h: u64, _k: RString, _t: u64) -> FfiFuture {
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
    ready_ok(b"true".to_vec())
}
extern "C" fn k_setnx(_h: u64, _k: RString, _v: RString, _t: u64) -> FfiFuture {
    ready_ok(b"true".to_vec())
}
extern "C" fn k_getset(_h: u64, _k: RString, _v: RString, t: u64) -> FfiFuture {
    LAST_TTL.store(t, Ordering::SeqCst);
    ready_ok(br#""prev""#.to_vec())
}
extern "C" fn k_close(_h: u64) {
    KV_CLOSED.fetch_add(1, Ordering::SeqCst);
}

fn kv_vt() -> &'static KVStoreVtable {
    static VT: std::sync::OnceLock<KVStoreVtable> = std::sync::OnceLock::new();
    VT.get_or_init(|| KVStoreVtable {
        connect: k_connect,
        get: k_get,
        set: k_set,
        del: k_del,
        expire: k_expire,
        incr: k_incr,
        cas: k_cas,
        setnx: k_setnx,
        get_set: k_getset,
        close: k_close,
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn kv_ttl_secs_and_getset_over_ffi() {
    assert_eq!(kv_ttl_secs(None), 0);
    assert_eq!(kv_ttl_secs(Some(std::time::Duration::from_millis(1500))), 2);
    let before = KV_CLOSED.load(Ordering::SeqCst);
    {
        let kv = FfiKVStore::new(7, kv_vt());
        let got = kv
            .getset("k", "v", Some(std::time::Duration::from_secs(3)))
            .await
            .unwrap();
        assert_eq!(got.as_deref(), Some("prev"));
        assert_eq!(LAST_TTL.load(Ordering::SeqCst), 3);
        let got2 = kv.getset("k", "v2", None).await.unwrap();
        assert_eq!(got2.as_deref(), Some("prev"));
        assert_eq!(LAST_TTL.load(Ordering::SeqCst), 0);
    }
    assert_eq!(KV_CLOSED.load(Ordering::SeqCst), before + 1);
}
