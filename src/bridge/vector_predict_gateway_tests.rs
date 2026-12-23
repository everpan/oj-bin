//! vector.* / predict.* 合规网关单测（Extras 注入假 GenericVtable）：
//! 覆盖白名单/维度/metric/consent/scope 闸与引擎委托、进度票据、取消路径。

use std::sync::Arc;

use oj_plugin_ffi::{FfiFuture, GenericVtable, RString, ready_ok};
use serde_json::{Value, json};

use super::predict::{ConsentGrant, PredictPolicy, PredictSection};
use super::runtime::{KillSwitch, RuntimePool, run_to_completion};
use super::vector::VectorSection;
use super::{Bridge, Extras, InMemoryKV, ReqState, SchemaRegistry};

fn fake_vt() -> &'static GenericVtable {
    extern "C" fn call(op: RString, args: RString) -> FfiFuture {
        let op_s = String::from(op);
        let args_s = String::from(args);
        let out = match op_s.as_str() {
            "createCollection" => json!({"created": true, "name": args_s}),
            "upsert" => json!({"upserted": 1}),
            "search" => json!({"matches": []}),
            "migrate" => json!({"ticket": "vt-fake-1", "total": 10}),
            "progress" => json!({"state": "done", "processed": 10, "total": 10}),
            "run" => {
                let a: Value = serde_json::from_str(&args_s).unwrap_or_default();
                json!({"status": "ok", "ticket": a["ticket"], "result": {"v": 1}})
            }
            "cancel" => json!({"cancelled": true}),
            _ => json!({"unknown": op_s}),
        };
        ready_ok(out.to_string().into_bytes())
    }
    Box::leak(Box::new(GenericVtable { call }))
}

fn axes() -> super::generic_axis::GenericAxisRegistry {
    super::generic_axis::registry_from(vec![
        ("vector".into(), "fake-vector".into(), fake_vt()),
        ("predict".into(), "fake-predict".into(), fake_vt()),
    ])
}

async fn run_gw(extras: Extras, src: &str) -> Value {
    let bridge = Bridge::with_dbs_and_loader(
        Default::default(),
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
        None,
        extras,
    );
    let pool = RuntimePool::new(bridge.stable(), false, Arc::new(KillSwitch::default()));
    let mut rt = pool.checkout().await.unwrap();
    run_to_completion(&mut rt, "gw.js", src.to_string())
        .await
        .unwrap();
    let op_state = super::runtime::op_state(&rt);
    let g = op_state.borrow();
    serde_json::from_slice(&g.borrow::<ReqState>().response.clone().unwrap()).unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn vector_gateway_happy_path_and_policy_gates() {
    let extras = Extras {
        vector_axes: Some(axes()),
        vector_section: Some(Arc::new(VectorSection {
            collections: vec!["docs".into()],
            max_dimension: 8,
            max_vectors: 10,
            ..Default::default()
        })),
        ..Default::default()
    };
    let v = run_gw(
        extras,
        r#"(async () => {
          const created = await vector.createCollection({name:"docs", dimension:4});
          const upserted = await vector.upsert({collection:"docs", vectors:[{id:"v1", vector:[1,2,3,4]}]});
          const found = await vector.search({collection:"docs", vector:[1,2,3,4], topK:2});
          const mig = await vector.migrate({collection:"docs", dimension:4, rebuildIndex:true});
          const prog = await vector.progress(mig.ticket);
          const errs = {};
          const steps = {
            badCollection: () => vector.createCollection({name:"secret", dimension:4}),
            badDim: () => vector.createCollection({name:"docs", dimension:99}),
            badMetric: () => vector.createCollection({name:"docs", dimension:4, metric:"hamming"}),
            badPayload: () => vector.createCollection({name:"docs"}),
            badUpsertCount: () => vector.upsert({collection:"docs", vectors:[]}),
            badSearchDim: () => vector.search({collection:"docs", vector:[]}),
            unknownTicket: () => vector.progress("vt-unknown"),
          };
          for (const [k, fn] of Object.entries(steps)) {
            try { await fn(); errs[k] = "OK"; } catch (e) { errs[k] = String(e.message); }
          }
          json.ok({created, upserted, found, mig, prog, errs});
        })();"#,
    )
    .await;
    assert_eq!(v["code"], 0, "{v}");
    let d = &v["data"];
    assert_eq!(d["created"]["created"], json!(true));
    assert_eq!(d["upserted"]["upserted"], json!(1));
    assert_eq!(d["mig"]["ticket"], json!("vt-fake-1"));
    assert_eq!(d["prog"]["state"], json!("done"));
    for k in [
        "badCollection",
        "badDim",
        "badMetric",
        "badPayload",
        "badUpsertCount",
        "badSearchDim",
        "unknownTicket",
    ] {
        assert_ne!(d["errs"][k], json!("OK"), "{k} should reject");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn predict_gateway_consent_scope_and_cancel() {
    let extras = Extras {
        predict_axes: Some(axes()),
        predict_section: Some(Arc::new(PredictSection {
            policy: PredictPolicy {
                allowed_sources: vec!["db:main.*".into()],
                grants: vec![ConsentGrant {
                    id: "g1".into(),
                    scopes: vec!["db:main.users".into()],
                    not_after_ms: None,
                }],
            },
            ..Default::default()
        })),
        ..Default::default()
    };
    let v = run_gw(
        extras,
        r#"(async () => {
          const ok = await predict.run({pql:"SELECT 1", dataScope:{sources:["db:main.users"]}, consent:{grantId:"g1"}});
          const cancel = await predict.cancel({ticket: ok.trace.ticket});
          const errs = {};
          const steps = {
            badPayload: () => predict.run({pql: 123}),
            badScope: () => predict.run({pql:"SELECT 1", dataScope:{sources:["db:evil.users"]}, consent:{grantId:"g1"}}),
            noGrant: () => predict.run({pql:"SELECT 1", dataScope:{sources:["db:main.users"]}, consent:{grantId:"nope"}}),
            badCancel: () => predict.cancel({ticket:""}),
          };
          for (const [k, fn] of Object.entries(steps)) {
            try { await fn(); errs[k] = "OK"; } catch (e) { errs[k] = String(e.message); }
          }
          json.ok({ok, cancel, errs});
        })();"#,
    )
    .await;
    assert_eq!(v["code"], 0, "{v}");
    let d = &v["data"];
    assert_eq!(d["ok"]["trace"]["status"], json!("ok"));
    assert_eq!(d["ok"]["result"]["v"], json!(1));
    assert_eq!(d["cancel"]["cancelled"], json!(true));
    for k in ["badPayload", "badScope", "noGrant", "badCancel"] {
        assert_ne!(d["errs"][k], json!("OK"), "{k} should reject");
    }
}

/// 契约违背 / 拒绝 / 超时 / cancel 错误路径（fake_vt 按 pql 注入响应分支）。
fn fake_vt_contract() -> &'static GenericVtable {
    extern "C" fn call(op: RString, args: RString) -> FfiFuture {
        let op_s = String::from(op);
        let a: Value = serde_json::from_str(&String::from(args)).unwrap_or_default();
        let pql = a["pql"].as_str().unwrap_or("");
        match op_s.as_str() {
            "run" if pql == "__engine_err" => {
                oj_plugin_ffi::ready_err("SELECT 1 failed: SELECT 1 boom ".repeat(20))
            }
            "run" if pql == "__ticket_mismatch" => ready_ok(
                json!({"ticket": "wrong", "result": {"v": 1}})
                    .to_string()
                    .into_bytes(),
            ),
            "run" if pql == "__missing_result" => {
                ready_ok(json!({"ticket": a["ticket"]}).to_string().into_bytes())
            }
            "run" if pql == "__timeout" => {
                // 永不 ready：宿主 timeout_ms 到点后走超时 + cancel 分派。
                extern "C" fn poll(_: *mut std::ffi::c_void) -> i32 {
                    0
                }
                extern "C" fn take(
                    _: *mut std::ffi::c_void,
                ) -> oj_plugin_ffi::RResult<oj_plugin_ffi::RBytes, RString> {
                    oj_plugin_ffi::RResult::Err("pending".into())
                }
                extern "C" fn free(_: *mut std::ffi::c_void) {}
                FfiFuture {
                    state: std::ptr::null_mut(),
                    poll,
                    take,
                    free,
                }
            }
            "cancel" => ready_ok(json!({"cancelled": true}).to_string().into_bytes()),
            _ => ready_ok(json!({"status": "noop"}).to_string().into_bytes()),
        }
    }
    Box::leak(Box::new(GenericVtable { call }))
}

#[tokio::test(flavor = "current_thread")]
async fn predict_gateway_contract_deny_and_timeout_paths() {
    let base_grants = vec![
        ConsentGrant {
            id: "g1".into(),
            scopes: vec!["db:main.users".into()],
            not_after_ms: None,
        },
        ConsentGrant {
            id: "expired".into(),
            scopes: vec!["db:main.users".into()],
            not_after_ms: Some(1),
        },
    ];
    let section = || PredictSection {
        timeout_ms: 120,
        policy: PredictPolicy {
            allowed_sources: vec!["db:main.*".into()],
            grants: base_grants.clone(),
        },
        ..Default::default()
    };

    // 1) no_engine（predict_axes=None）
    let v = run_gw(
        Extras {
            predict_section: Some(Arc::new(section())),
            ..Default::default()
        },
        r#"(async () => {
          let err = null;
          try { await predict.run({pql:"SELECT 1", dataScope:{sources:["db:main.users"]}, consent:{grantId:"g1"}}); }
          catch (e) { err = String(e.message); }
          json.ok({err});
        })();"#,
    )
    .await;
    assert_eq!(v["code"], 0, "{v}");
    assert!(v["data"]["err"].as_str().unwrap().contains("not assembled"));

    // 2) 引擎契约错误 / 授权过期 / scopes 不足 / cancel 错载荷与未知 ticket
    let axes = super::generic_axis::registry_from(vec![(
        "predict".into(),
        "fake-contract".into(),
        fake_vt_contract(),
    )]);
    let v = run_gw(
        Extras {
            predict_axes: Some(axes),
            predict_section: Some(Arc::new(section())),
            ..Default::default()
        },
        r#"(async () => {
          const ok = (pql) => predict.run({pql, dataScope:{sources:["db:main.users"]}, consent:{grantId:"g1"}});
          const errs = {};
          const steps = {
            expired: () => predict.run({pql:"SELECT 1", dataScope:{sources:["db:main.users"]}, consent:{grantId:"expired", scopes:["db:main.users"]}}),
            scopesInsufficient: () => predict.run({pql:"SELECT 1", dataScope:{sources:["db:main.users"]}, consent:{grantId:"g1", scopes:["db:other.users"]}}),
            engineErr: () => ok("__engine_err"),
            ticketMismatch: () => ok("__ticket_mismatch"),
            missingResult: () => ok("__missing_result"),
            timeout: () => ok("__timeout"),
            badCancelPayload: () => predict.cancel(123),
            unknownCancel: () => predict.cancel({ticket:"gt-unknown"}),
          };
          for (const [k, fn] of Object.entries(steps)) {
            try { await fn(); errs[k] = "OK"; } catch (e) { errs[k] = String(e.message); }
          }
          json.ok({errs});
        })();"#,
    )
    .await;
    assert_eq!(v["code"], 0, "{v}");
    let e = &v["data"]["errs"];
    assert!(e["expired"].as_str().unwrap().contains("expired"), "{e}");
    assert!(
        e["scopesInsufficient"]
            .as_str()
            .unwrap()
            .contains("scopes_insufficient"),
        "{e}"
    );
    assert!(
        e["engineErr"].as_str().unwrap().contains("engine failed"),
        "{e}"
    );
    assert!(
        e["ticketMismatch"].as_str().unwrap().contains("ticket"),
        "{e}"
    );
    assert!(
        e["missingResult"].as_str().unwrap().contains("missing"),
        "{e}"
    );
    assert!(e["timeout"].as_str().unwrap().contains("timed out"), "{e}");
    assert!(
        e["badCancelPayload"].as_str().unwrap().contains("payload"),
        "{e}"
    );
    assert_eq!(e["unknownCancel"], json!("OK"));
}
