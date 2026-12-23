use super::*;
use oj_plugin_ffi::{FfiFuture, RBytes, RResult, RString, RVec, ready_ok};
use std::path::PathBuf;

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
extern "C" fn auth_verify(
    _p: RString,
    _m: RString,
    _a: RString,
    _h: RString,
) -> RResult<RString, RString> {
    RResult::Ok(RString::from("{}"))
}
extern "C" fn es_index(_h: u64, _i: RString, _id: RString, _b: RString) -> FfiFuture {
    ready_ok(b"{}".to_vec())
}
extern "C" fn es_search(_h: u64, _i: RString, _b: RString) -> FfiFuture {
    ready_ok(b"{}".to_vec())
}
extern "C" fn es_close(_h: u64) {}
extern "C" fn ev_conn(_c: RString) -> FfiFuture {
    ready_ok(b"{\"handle\":1}".to_vec())
}
extern "C" fn ev_pub(_h: u64, _t: RString, _d: RBytes) -> FfiFuture {
    ready_ok(b"{}".to_vec())
}
extern "C" fn ev_sub(_h: u64, _t: RString, _g: RString) -> FfiFuture {
    ready_ok(b"{}".to_vec())
}
extern "C" fn ev_close(_h: u64) {}

static AUTH_VT: oj_plugin_ffi::AuthGuardVtable = oj_plugin_ffi::AuthGuardVtable {
    verify: auth_verify,
};
static ES_VT: oj_plugin_ffi::EsBackendVtable = oj_plugin_ffi::EsBackendVtable {
    search: es_search,
    index_doc: es_index,
    delete_doc: es_search,
    close: es_close,
};
static EV_VT: oj_plugin_ffi::EventBrokerVtable = oj_plugin_ffi::EventBrokerVtable {
    connect: ev_conn,
    publish: ev_pub,
    subscribe: ev_sub,
    close: ev_close,
};

fn mk_loaded(reg: Registrations) -> LoadedPlugin {
    LoadedPlugin {
        descriptor: PluginDescriptor {
            name: RString::from("oj-kafka"),
            semver: RString::from("0.1.0"),
            abi_version: ABI_VERSION,
            fingerprint: RString::from("fp"),
            desc: RString::from("desc"),
        },
        registrations: reg,
        generic_axes: Vec::new(),
        config_key: None,
        caps: None,
    }
}

#[test]
fn adapter_some_constructors_and_all_load_error_displays() {
    let db_vt = Box::leak(Box::new(oj_plugin_ffi::DataAccessorVtable {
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
        describe: d_describe_ok,
    }));
    let loaded = mk_loaded(Registrations {
        db: Some(db_vt),
        auth: Some(&AUTH_VT),
        es: Some(&ES_VT),
        bus: Some(&EV_VT),
        ..Default::default()
    });
    assert!(auth_guard(&loaded).is_some());
    assert!(bus_backend(&loaded).is_some());
    assert!(es_backend(&loaded).is_some());
    assert!(db_backend(&loaded).unwrap().is_some());

    let cap_err =
        crate::bridge::dialect_caps::caps_from_json("{\"dialect\":\"mysql\"}").unwrap_err();
    let p = PathBuf::from("/tmp/oj-plug-cov2");
    let errs = vec![
        PluginLoadError::FileMissing { path: p.clone() },
        PluginLoadError::PlatformMismatch {
            path: p.clone(),
            detail: "arch".into(),
        },
        PluginLoadError::DependencyResolution {
            path: p.clone(),
            loader_text: "ldd".into(),
        },
        PluginLoadError::AbiMismatch {
            plugin: 1,
            host: ABI_VERSION,
            plugin_fp: "a".into(),
            host_fp: "b".into(),
        },
        PluginLoadError::ExtraPluginFile { path: p.clone() },
        PluginLoadError::SymbolMissing {
            path: p,
            symbol: "sym",
        },
        PluginLoadError::BadCaps { source: cap_err },
        PluginLoadError::IdentityMismatch {
            expected: "e".into(),
            actual: "a".into(),
        },
        PluginLoadError::InitFailed {
            name: "n".into(),
            detail: "d".into(),
        },
    ];
    for e in &errs {
        assert!(!e.to_string().is_empty());
    }
}
