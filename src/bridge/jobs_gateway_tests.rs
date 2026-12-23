//! jobs.* JS 网关覆盖（真实 sqlite::memory: 信任根）：
//! acquire / check / renew / release / audit / auditQuery 全链 + 参数校验错路径。

use std::sync::Arc;

use serde_json::Value;

use super::runtime::{KillSwitch, RuntimePool, run_to_completion};
use super::{Bridge, InMemoryKV, ReqState, SchemaRegistry, SqlxAccessor};

async fn run_js(src: &str) -> Value {
    let da = SqlxAccessor::arc("sqlite::memory:").await.unwrap();
    let mut dbs = std::collections::HashMap::new();
    dbs.insert("default".to_string(), da as Arc<dyn super::DataAccessor>);
    let bridge = Bridge::with_dbs(
        dbs,
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
    );
    let pool = RuntimePool::new(bridge.stable(), false, Arc::new(KillSwitch::default()));
    let mut rt = pool.checkout().await.unwrap();
    run_to_completion(&mut rt, "jobs_gateway.js", src.to_string())
        .await
        .unwrap();
    let state = super::runtime::op_state(&rt);
    let g = state.borrow();
    serde_json::from_slice(&g.borrow::<ReqState>().response.clone().unwrap()).unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn jobs_gateway_full_lifecycle_and_queue_promotion() {
    let v = run_js(
        r#"(async () => {
          const base = { job: "nightly", tenant: "t1", slot: "r1" };
          const a = await jobs.acquire({ ...base, owner: "inst-A", overlap: "queue" });
          const dup = await jobs.acquire({ ...base, owner: "inst-B", overlap: "queue" });
          const ok1 = await jobs.check({ ...base, fence: a.fence });
          const bad = await jobs.check({ ...base, fence: a.fence + 999 });
          const ren = await jobs.renew({ ...base, fence: a.fence, ttlMs: 5000 });
          const audit = await jobs.audit({ ...base, event: "STEP_DONE", detail: { n: 1 } });
          const rel = await jobs.release({ ...base, fence: a.fence });
          // 排队方凭提升后的 fence 领跑，再释放。
          const b = await jobs.acquire({ ...base, owner: "inst-B", overlap: "queue" });
          const rel2 = await jobs.release({ ...base, fence: b.fence });
          const stale = await jobs.check({ ...base, fence: a.fence });
          const q = await jobs.auditQuery({ job: "nightly", tenant: "t1", limit: 10 });
          json.ok({ a, dup, ok1, bad, ren, audit, rel, b, rel2, stale, q });
        })();"#,
    )
    .await;
    assert_eq!(v["code"], 0, "{v}");
    let d = &v["data"];
    assert_eq!(d["a"]["acquired"], true);
    assert_eq!(d["dup"]["queued"], true);
    assert_eq!(d["ok1"]["valid"], true);
    assert_eq!(d["bad"]["valid"], false);
    assert_eq!(d["ren"]["renewed"], true);
    assert_eq!(d["audit"]["ok"], true);
    assert_eq!(d["rel"]["released"], true);
    assert_eq!(d["rel"]["promoted"]["owner"], "inst-B");
    assert_eq!(d["b"]["fence"], d["rel"]["promoted"]["fence"]);
    assert_eq!(d["rel2"]["released"], true);
    assert_eq!(d["stale"]["valid"], false);
    assert!(d["q"]["events"].as_array().unwrap().len() >= 3);
}

#[tokio::test(flavor = "current_thread")]
async fn jobs_gateway_validation_errors() {
    let v = run_js(
        r#"(async () => {
          const out = {};
          const cases = {
            badJob: () => jobs.acquire({ job: "x".repeat(200), tenant: "t", slot: "s", owner: "o" }),
            badOverlap: () => jobs.acquire({ job: "j", tenant: "t", slot: "s", owner: "o", overlap: "evil" }),
            badCheckKey: () => jobs.check({ job: "", tenant: "t", slot: "s", fence: 1 }),
            ttlTooBig: () => jobs.renew({ job: "j", tenant: "t", slot: "s", fence: 1, ttlMs: 999999999 }),
            badEvent: () => jobs.audit({ job: "j", tenant: "t", slot: "s", event: "" }),
            badReleaseKey: () => jobs.release({ job: "j", tenant: "y".repeat(200), slot: "s", fence: 1 }),
          };
          for (const [k, fn] of Object.entries(cases)) {
            try { out[k] = "OK:" + JSON.stringify(await fn()); }
            catch (e) { out[k] = String(e.message || e); }
          }
          // 合法参数但 fence 不存在 → 明确 false / released=false（非异常）
          out.checkMissing = await jobs.check({ job: "j", tenant: "t", slot: "s", fence: 42 });
          out.releaseMissing = await jobs.release({ job: "j", tenant: "t", slot: "s", fence: 42 });
          out.renewMissing = await jobs.renew({ job: "j", tenant: "t", slot: "s", fence: 42, ttlMs: 0 });
          out.auditQuery = await jobs.auditQuery({ limit: 0 });
          json.ok(out);
        })();"#,
    )
    .await;
    assert_eq!(v["code"], 0, "{v}");
    let d = &v["data"];
    for key in [
        "badJob",
        "badOverlap",
        "badCheckKey",
        "ttlTooBig",
        "badEvent",
        "badReleaseKey",
    ] {
        assert!(
            !d[key].as_str().unwrap().starts_with("OK:"),
            "{key}: {}",
            d[key]
        );
    }
    assert_eq!(d["checkMissing"]["valid"], false);
    assert_eq!(d["releaseMissing"]["released"], false);
    assert_eq!(d["renewMissing"]["renewed"], false);
    assert!(d["auditQuery"]["events"].is_array());
}
