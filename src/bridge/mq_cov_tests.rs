use super::*;
use crate::bridge::{Bridge, NamedRegistry};
use std::sync::atomic::{AtomicBool, AtomicUsize};

static CLOSES: AtomicUsize = AtomicUsize::new(0);

extern "C" fn c_connect(_cfg: oj_plugin_ffi::RString) -> oj_plugin_ffi::FfiFuture {
    oj_plugin_ffi::ready_ok(br#"{"handle":42}"#)
}
extern "C" fn c_connect_nohandle(_cfg: oj_plugin_ffi::RString) -> oj_plugin_ffi::FfiFuture {
    oj_plugin_ffi::ready_ok(b"{}".to_vec())
}
extern "C" fn c_close(_h: u64) {
    CLOSES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}
extern "C" fn c_call(
    _h: u64,
    m: oj_plugin_ffi::RString,
    p: oj_plugin_ffi::RString,
) -> oj_plugin_ffi::FfiFuture {
    match &*m {
        "badjson" => oj_plugin_ffi::ready_ok(b"not-json".to_vec()),
        "fail" => oj_plugin_ffi::ready_err("boom-fail"),
        _ => {
            let out = format!(r#"{{"m":"{}","p":{}}}"#, &*m, &*p);
            oj_plugin_ffi::ready_ok(out.into_bytes())
        }
    }
}

fn vt_ok() -> &'static oj_plugin_ffi::MqVtable {
    static VT: std::sync::OnceLock<oj_plugin_ffi::MqVtable> = std::sync::OnceLock::new();
    VT.get_or_init(|| oj_plugin_ffi::MqVtable {
        connect: c_connect,
        call: c_call,
        close: c_close,
    })
}
fn vt_nohandle() -> &'static oj_plugin_ffi::MqVtable {
    static VT: std::sync::OnceLock<oj_plugin_ffi::MqVtable> = std::sync::OnceLock::new();
    VT.get_or_init(|| oj_plugin_ffi::MqVtable {
        connect: c_connect_nohandle,
        call: c_call,
        close: c_close,
    })
}

#[tokio::test(flavor = "current_thread")]
async fn ffi_connect_ffi_call_bad_json_err_and_drop_close() {
    let before = CLOSES.load(std::sync::atomic::Ordering::SeqCst);
    let inst = MqInstance::ffi_connect(
        "kafka",
        vt_ok(),
        "{}".into(),
        std::time::Duration::from_millis(1),
    )
    .await
    .unwrap();
    assert_eq!(inst.kind, "kafka");
    let v = (inst.call)("send".to_string(), serde_json::json!({"a":1}))
        .await
        .unwrap();
    assert_eq!(v["m"], "send");
    assert_eq!(v["p"]["a"], 1);
    let e1 = (inst.call)("badjson".to_string(), serde_json::json!({}))
        .await
        .unwrap_err();
    assert!(e1.to_string().contains("bad result json"), "{e1}");
    let e2 = (inst.call)("fail".to_string(), serde_json::json!({}))
        .await
        .unwrap_err();
    assert!(e2.to_string().contains("boom-fail"), "{e2}");
    drop(inst);
    assert_eq!(CLOSES.load(std::sync::atomic::Ordering::SeqCst), before + 1);

    let err = match MqInstance::ffi_connect(
        "rabbit",
        vt_nohandle(),
        "{}".into(),
        std::time::Duration::from_millis(1),
    )
    .await
    {
        Ok(_) => panic!("expected missing handle error"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("missing handle"), "{err}");
}

#[tokio::test(flavor = "current_thread")]
async fn op_mq_call_unknown_kind_rabbit_gated_and_error_map() {
    for tasks_flag in [None, Some(Arc::new(AtomicBool::new(false)))] {
        let mut kreg = NamedRegistry::new();
        kreg.register(
            "default",
            Arc::new(MqInstance::new(
                "kafka",
                Arc::new(|m: String, _p: serde_json::Value| {
                    Box::pin(async move { Err(format!("kerr-{m}").into()) })
                }),
            )),
        )
        .unwrap();
        let mut rreg = NamedRegistry::new();
        rreg.register(
            "default",
            Arc::new(MqInstance::new(
                "rabbit",
                Arc::new(|_m: String, _p: serde_json::Value| {
                    Box::pin(async move { Ok(serde_json::json!({"r":1})) })
                }),
            )),
        )
        .unwrap();
        let b = Bridge::with_dbs_and_loader(
            std::collections::HashMap::new(),
            Arc::new(crate::bridge::InMemoryKV::new()),
            crate::bridge::SchemaRegistry::new(),
            false,
            None,
            crate::bridge::Extras {
                kafkas: Some(Arc::new(kreg)),
                rabbits: Some(Arc::new(rreg)),
                tasks_flag: tasks_flag.clone(),
                ..Default::default()
            },
        );
        let src = r#"(async () => {
          const hasBad = __ojMq.has("badkind", "default");
          const hasDef = __ojMq.has("kafka", "default");
          let e1, e2, r1, e3;
          try { await __ojMq.call("badkind", "default", "send", {}); } catch (e) { e1 = String(e); }
          try { e2 = await __ojMq.call("rabbit", "default", "kind", {}); } catch (e) { e2 = String(e); }
          try { await __ojMq.call("kafka", "missing", "send", {}); } catch (e) { e3 = String(e); }
          try { await Kafka("default").commit({}); } catch (e) { r1 = String(e); }
          const sendErr = await Kafka("default").send("t", {value:1}).then(r => "unexpected", e => String(e));
          json.ok({ hasBad, hasDef, e1, e2, e3, r1, sendErr });
        })()"#;
        let cap = b
            .run_with(src, crate::bridge::RequestInfo::default())
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&cap.body).unwrap();
        let d = &body["data"];
        assert_eq!(d["hasBad"], false);
        assert_eq!(d["hasDef"], true);
        assert!(
            d["e1"].as_str().unwrap_or("").contains("unknown kind"),
            "{body}"
        );
        assert_eq!(d["e2"]["r"], 1, "{body}");
        assert!(
            d["e3"].as_str().unwrap_or("").contains("no kafka instance"),
            "{body}"
        );
        if tasks_flag.is_some() {
            assert!(
                d["r1"].as_str().unwrap_or("").contains("kerr-commit"),
                "{body}"
            );
        } else {
            assert!(
                d["r1"].as_str().unwrap_or("").contains("task context"),
                "{body}"
            );
        }
        assert!(
            d["sendErr"].as_str().unwrap_or("").contains("kerr-send"),
            "{body}"
        );
    }
}
