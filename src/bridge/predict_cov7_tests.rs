use super::*;
use crate::bridge::handle_core::Owner;
use crate::bridge::runtime::{KillSwitch, RuntimePool, run_to_completion};
use crate::bridge::{Bridge, Extras, InMemoryKV, ReqState, SchemaRegistry, StableState};
use oj_plugin_ffi::{FfiFuture, GenericVtable, RString, ready_ok};
use serde_json::{Value, json};
use std::sync::Arc;

static P_ST: std::sync::Mutex<Option<Arc<StableState>>> = std::sync::Mutex::new(None);

fn late_vt() -> &'static GenericVtable {
    extern "C" fn call(op: RString, args: RString) -> FfiFuture {
        if op.as_str() == "run" {
            let a: Value = serde_json::from_str(&String::from(args)).unwrap_or_default();
            let t = a["ticket"].as_str().unwrap_or("").to_string();
            if let Some(st) = P_ST.lock().unwrap().as_ref() {
                let mut g = st
                    .predict_cancelled
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(e) = g.entries.get_mut(&t) {
                    e.cancelled = true;
                }
            }
            return ready_ok(
                json!({"ticket": t, "result": {"v": 1}})
                    .to_string()
                    .into_bytes(),
            );
        }
        ready_ok(json!({"cancelled": true}).to_string().into_bytes())
    }
    Box::leak(Box::new(GenericVtable { call }))
}

async fn run_p(
    axes: Option<crate::bridge::generic_axis::GenericAxisRegistry>,
    seed_forb: bool,
    src: &str,
) -> Value {
    let section = PredictSection {
        policy: PredictPolicy {
            allowed_sources: vec!["db:main.*".into()],
            grants: vec![ConsentGrant {
                id: "g1".into(),
                scopes: vec!["db:main.users".into()],
                not_after_ms: None,
            }],
        },
        ..Default::default()
    };
    let b = Bridge::with_dbs_and_loader(
        Default::default(),
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
        None,
        Extras {
            predict_axes: axes,
            predict_section: Some(Arc::new(section)),
            ..Default::default()
        },
    );
    let st = b.stable();
    *P_ST.lock().unwrap() = Some(st.clone());
    if seed_forb {
        let other = Owner {
            tenant: Some("evil".into()),
            user: Some("other".into()),
            module: None,
            source: "test",
        };
        st.predict_cancelled
            .track("t-forb", &other, "fp", &[], "g1");
        let me = Owner {
            tenant: None,
            user: None,
            module: None,
            source: "test",
        };
        st.predict_cancelled.track("t-cap", &me, "fp", &[], "g1");
    }
    let pool = RuntimePool::new(st, false, Arc::new(KillSwitch::default()));
    let mut rt = pool.checkout().await.unwrap();
    run_to_completion(&mut rt, "p.js", src.to_string())
        .await
        .unwrap();
    let op_state = crate::bridge::runtime::op_state(&rt);
    let g = op_state.borrow();
    serde_json::from_slice(&g.borrow::<ReqState>().response.clone().unwrap()).unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn predict_late_cancel_forbidden_and_capability_missing() {
    let axes = crate::bridge::generic_axis::registry_from(vec![(
        "predict".into(),
        "fake".into(),
        late_vt(),
    )]);
    let v = run_p(Some(axes), true, r#"(async () => {
      const out = {};
      try { await predict.run({pql:"SELECT 1", dataScope:{sources:["db:main.users"]}, consent:{grantId:"g1"}}); out.late="OK"; }
      catch (e) { out.late = String(e.message || e); }
      try { await predict.cancel({ticket:"t-forb"}); out.forb="OK"; }
      catch (e) { out.forb = String(e.message || e); }
      json.ok(out);
    })()"#).await;
    assert_ne!(v["data"]["late"], json!("OK"), "{v}");
    assert_ne!(v["data"]["forb"], json!("OK"), "{v}");

    let v2 = run_p(
        None,
        true,
        r#"(async () => {
      const r = await predict.cancel({ticket:"t-cap"});
      json.ok(r);
    })()"#,
    )
    .await;
    assert_eq!(v2["code"], 0, "{v2}");
}
