use super::*;
use oj_plugin_ffi::{FfiFuture, RString, RVec, ready_ok};

#[test]
fn host_log_all_levels() {
    for lvl in [0u8, 1, 2, 3, 4, 5, 255] {
        host_log(lvl, RString::from("hello-plugin-log"));
    }
}

extern "C" fn d_noop_f(_c: RString) -> FfiFuture {
    ready_ok(b"{}".to_vec())
}
extern "C" fn d_noop_q(_h: u64, _s: RString, _p: RString) -> FfiFuture {
    ready_ok(b"[]".to_vec())
}
extern "C" fn d_noop_tx(_h: u64, _t: u64, _s: RString, _p: RString) -> FfiFuture {
    ready_ok(b"[]".to_vec())
}
extern "C" fn d_noop_txs(_h: u64, _t: u64, _s: RString, _p: RString) -> FfiFuture {
    ready_ok(b"0".to_vec())
}
extern "C" fn d_begin(_h: u64) -> FfiFuture {
    ready_ok(br#"{"tx_id":1}"#.to_vec())
}
extern "C" fn d_commit(_h: u64, _t: u64) -> FfiFuture {
    ready_ok(b"{}".to_vec())
}
extern "C" fn d_dialect(_h: u64) -> RString {
    RString::from("mysql")
}
extern "C" fn d_close(_h: u64) {}
extern "C" fn d_schemes() -> RVec<RString> {
    RVec::new()
}
extern "C" fn d_stream_open(_h: u64, _s: RString, _p: RString) -> FfiFuture {
    ready_ok(b"{}".to_vec())
}
extern "C" fn d_stream_next(_h: u64, _s: u64) -> FfiFuture {
    ready_ok(b"{}".to_vec())
}
extern "C" fn d_stream_close(_h: u64, _s: u64) -> FfiFuture {
    ready_ok(b"{}".to_vec())
}
extern "C" fn d_describe_ok() -> RString {
    RString::from(r#"{"dialect":"mysql","capabilities":["placeholder_q","id_two_step"]}"#)
}
extern "C" fn d_describe_bad() -> RString {
    RString::from(r#"{"dialect":"mysql"}"#)
}

fn db_vt(describe: extern "C" fn() -> RString) -> &'static oj_plugin_ffi::DataAccessorVtable {
    Box::leak(Box::new(oj_plugin_ffi::DataAccessorVtable {
        connect: d_noop_f,
        query: d_noop_q,
        exec: d_noop_q,
        begin: d_begin,
        tx_query: d_noop_tx,
        tx_exec: d_noop_txs,
        tx_commit: d_commit,
        tx_rollback: d_commit,
        dialect: d_dialect,
        close: d_close,
        schemes: d_schemes,
        stream_open: d_stream_open,
        stream_next: d_stream_next,
        stream_cancel: d_stream_next,
        stream_close: d_stream_close,
        describe,
    }))
}

fn loaded_with_db(db: Option<&'static oj_plugin_ffi::DataAccessorVtable>) -> LoadedPlugin {
    LoadedPlugin {
        descriptor: PluginDescriptor {
            name: RString::from("oj-db-mysql"),
            semver: RString::from("0.1.0"),
            abi_version: ABI_VERSION,
            fingerprint: RString::from("fp"),
            desc: RString::from("desc"),
        },
        registrations: Registrations {
            db,
            ..Default::default()
        },
        generic_axes: Vec::new(),
        config_key: None,
        caps: None,
    }
}

#[test]
fn db_backend_none_ok_and_bad_caps() {
    assert!(db_backend(&loaded_with_db(None)).unwrap().is_none());
    assert!(
        db_backend(&loaded_with_db(Some(db_vt(d_describe_ok))))
            .unwrap()
            .is_some()
    );
    assert!(db_backend(&loaded_with_db(Some(db_vt(d_describe_bad)))).is_err());
    assert!(auth_guard(&loaded_with_db(None)).is_none());
    assert!(es_backend(&loaded_with_db(None)).is_none());
    assert!(bus_backend(&loaded_with_db(None)).is_none());
}
