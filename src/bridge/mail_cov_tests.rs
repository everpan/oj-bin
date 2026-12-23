use super::*;
use crate::bridge::BridgeResult;
use crate::bridge::bus::{Bus, EventBroker};
use oj_plugin_ffi::{FfiFuture, MailVtable, RString, RVec, ready_err, ready_ok};

static DRAIN_MODE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static SUB_MODE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

extern "C" fn poll_zero(_: *mut std::ffi::c_void) -> i32 {
    0
}
extern "C" fn poll_two(_: *mut std::ffi::c_void) -> i32 {
    2
}

extern "C" fn m_submit(
    _k: RString,
    req: RString,
    _atts: RVec<oj_plugin_ffi::MailAttachment>,
) -> FfiFuture {
    if req[..].contains(CONTROL_KEY) {
        match DRAIN_MODE.load(std::sync::atomic::Ordering::SeqCst) {
            1 => {
                let mut f = ready_ok(b"{}".to_vec());
                f.poll = poll_zero;
                f
            }
            2 => ready_err("drain-fail"),
            3 => {
                let mut f = ready_ok(b"{}".to_vec());
                f.poll = poll_two;
                f
            }
            4 => ready_ok(b"not-json".to_vec()),
            _ => ready_ok(br#"{"code":0,"msg":"ok","data":{"drained":true}}"#.to_vec()),
        }
    } else {
        match SUB_MODE.load(std::sync::atomic::Ordering::SeqCst) {
            1 => ready_ok(br#"{"jobId":"j2"}"#.to_vec()),
            2 => ready_ok(b"not-json".to_vec()),
            3 => ready_err("smtp-down"),
            _ => ready_ok(br#"{"code":0,"msg":"ok","data":{"jobId":"j1"}}"#.to_vec()),
        }
    }
}

static MAIL_VT: MailVtable = MailVtable { submit: m_submit };

fn own() -> MailOwner {
    MailOwner {
        profile: "p".into(),
        module: "m".into(),
        tenant: "t".into(),
    }
}

struct NoopMail {
    cfg: MailConfig,
    router: MailResultRouter,
}
#[async_trait::async_trait]
impl MailBackend for NoopMail {
    async fn submit(
        &self,
        _key: &str,
        _req: String,
        _atts: Vec<ParsedAttachment>,
    ) -> BridgeResult<Value> {
        Ok(json!({"code": 0}))
    }
    fn config(&self) -> &MailConfig {
        &self.cfg
    }
    fn router(&self) -> &MailResultRouter {
        &self.router
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ffi_mail_submit_drain_and_router_outcomes() {
    use std::sync::atomic::Ordering;
    let bus: Arc<dyn EventBroker> = Arc::new(Bus::new());
    let backend = FfiMailBackend::new(&MAIL_VT, MailConfig::default(), bus.clone());
    let _cfg = MailBackend::config(&backend);
    let _ = backend.router();

    let att = ParsedAttachment {
        filename: "a.txt".into(),
        mime: "text/plain".into(),
        bytes: vec![1, 2],
    };
    SUB_MODE.store(0, Ordering::SeqCst);
    let v = MailBackend::submit(&backend, "default", "{}".into(), vec![att])
        .await
        .unwrap();
    assert_eq!(v["data"]["jobId"], json!("j1"));
    SUB_MODE.store(1, Ordering::SeqCst);
    let v = MailBackend::submit(&backend, "default", "{}".into(), Vec::new())
        .await
        .unwrap();
    assert_eq!(v["data"]["jobId"], json!("j2"));
    SUB_MODE.store(2, Ordering::SeqCst);
    assert!(
        MailBackend::submit(&backend, "default", "{}".into(), Vec::new())
            .await
            .is_err()
    );
    SUB_MODE.store(3, Ordering::SeqCst);
    assert!(
        MailBackend::submit(&backend, "default", "{}".into(), Vec::new())
            .await
            .is_err()
    );
    SUB_MODE.store(0, Ordering::SeqCst);

    DRAIN_MODE.store(0, Ordering::SeqCst);
    let d = backend.drain(Duration::from_millis(10)).unwrap();
    assert_eq!(d["data"]["drained"], json!(true));
    DRAIN_MODE.store(1, Ordering::SeqCst);
    assert!(
        backend
            .drain(Duration::from_millis(10))
            .unwrap_err()
            .to_string()
            .contains("pending")
    );
    DRAIN_MODE.store(2, Ordering::SeqCst);
    assert!(
        backend
            .drain(Duration::from_millis(10))
            .unwrap_err()
            .to_string()
            .contains("drain-fail")
    );
    DRAIN_MODE.store(3, Ordering::SeqCst);
    assert!(
        backend
            .drain(Duration::from_millis(10))
            .unwrap_err()
            .to_string()
            .contains("poll=2")
    );
    DRAIN_MODE.store(4, Ordering::SeqCst);
    assert!(backend.drain(Duration::from_millis(10)).is_err());
    DRAIN_MODE.store(0, Ordering::SeqCst);

    let noop = NoopMail {
        cfg: MailConfig::default(),
        router: MailResultRouter::new(bus.clone()),
    };
    let nd = MailBackend::drain(&noop, Duration::from_secs(1)).unwrap();
    assert_eq!(nd["data"]["drained"], json!(false));

    let store = Arc::new(MailResultStore::default());
    let r = MailResultRouter::with_store(store.clone(), bus);
    assert!(Arc::ptr_eq(r.store(), &store));
    assert!(r.reserve("jr1", own()));
    let _ = r.complete("jr1", json!({"x": 1}));
    assert!(r.get("jr1", &own()).is_some());
    assert!(
        r.get(
            "jr1",
            &MailOwner {
                profile: "other".into(),
                module: "m".into(),
                tenant: "t".into()
            }
        )
        .is_none()
    );

    assert!(matches!(r.route(b"not-json"), RouteOutcome::BadPayload));
    assert!(matches!(
        r.route(br#"{"code":0,"msg":"ok","data":{}}"#),
        RouteOutcome::BadPayload
    ));
    assert!(matches!(
        r.route(br#"{"code":0,"msg":"ok","data":{"jobId":"never-res"}}"#),
        RouteOutcome::UnknownJob
    ));
    assert!(r.reserve("routed1", own()));
    let frame =
        json!({"code":0,"msg":"ok","data":{"jobId":"routed1","messageId":"mid-1"}}).to_string();
    assert!(matches!(r.route(frame.as_bytes()), RouteOutcome::Routed(_)));
    assert!(matches!(r.route(frame.as_bytes()), RouteOutcome::Duplicate));
}
