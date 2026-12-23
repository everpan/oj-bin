use super::*;
use crate::bridge::runtime::{KillSwitch, RuntimePool, run_to_completion};
use crate::bridge::{Bridge, Extras, InMemoryKV, ReqState, SchemaRegistry};
use oj_plugin_ffi::{FfiFuture, GenericVtable, RString, ready_ok};
use serde_json::{Value, json};
use std::sync::Arc;

fn v_vt() -> &'static GenericVtable {
    extern "C" fn call(op: RString, _a: RString) -> FfiFuture {
        let s = String::from(op);
        let out = match s.as_str() {
            "migrate" => json!({"ticket":"vt-weird-1","total":10}),
            "progress" => json!({"state":"bogus-state","processed":0,"total":10}),
            _ => json!({"ok":true}),
        };
        ready_ok(out.to_string().into_bytes())
    }
    Box::leak(Box::new(GenericVtable { call }))
}

#[tokio::test(flavor = "current_thread")]
async fn vector_upsert_search_migrate_policy_and_progress_unknown_state() {
    let b0 = Bridge::new(
        Arc::new(crate::bridge::InMemoryAccessor::new()),
        Arc::new(InMemoryKV::new()),
    );
    let st0 = b0.stable();
    st0.vector_progress.start("dup-ticket", 1);
    st0.vector_progress.start("dup-ticket", 2);

    let axes =
        crate::bridge::generic_axis::registry_from(vec![("vector".into(), "fake".into(), v_vt())]);
    let b = Bridge::with_dbs_and_loader(
        Default::default(),
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
        None,
        Extras {
            vector_axes: Some(axes),
            vector_section: Some(Arc::new(VectorSection {
                collections: vec!["docs".into()],
                max_dimension: 8,
                max_vectors: 10,
                ..Default::default()
            })),
            ..Default::default()
        },
    );
    let pool = RuntimePool::new(b.stable(), false, Arc::new(KillSwitch::default()));
    let mut rt = pool.checkout().await.unwrap();
    let src = r#"(async () => {
      const errs = {};
      const steps = {
        upBad: () => vector.upsert({collection:"secret", vectors:[{id:"1",vector:[1]}]}),
        seBad: () => vector.search({collection:"secret", vector:[1]}),
        miBadC: () => vector.migrate({collection:"secret", dimension:4}),
        miBadD: () => vector.migrate({collection:"docs", dimension:99}),
        progWeird: async () => { const m = await vector.migrate({collection:"docs", dimension:4}); return await vector.progress(m.ticket); },
      };
      for (const [k, f] of Object.entries(steps)) {
        try { await f(); errs[k] = "OK"; } catch (e) { errs[k] = String(e.message || e); }
      }
      json.ok(errs);
    })()"#.to_string();
    run_to_completion(&mut rt, "v.js", src).await.unwrap();
    let op_state = crate::bridge::runtime::op_state(&rt);
    let g = op_state.borrow();
    let v: Value =
        serde_json::from_slice(&g.borrow::<ReqState>().response.clone().unwrap()).unwrap();
    for k in ["upBad", "seBad", "miBadC", "miBadD", "progWeird"] {
        assert_ne!(v["data"][k], json!("OK"), "{k}: {v}");
    }
}
