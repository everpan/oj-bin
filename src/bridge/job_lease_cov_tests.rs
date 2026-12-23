use super::*;
use crate::bridge::{Bridge, InMemoryKV, RequestInfo, SchemaRegistry, SqlxAccessor};

async fn run_jobs(
    dbs: std::collections::HashMap<String, Arc<dyn DataAccessor>>,
    script: &str,
) -> Value {
    let b = Bridge::with_dbs(
        dbs,
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
    );
    let src = format!(
        "(async () => {{ try {{ json.ok(await (async () => ({}))()); }} catch (e) {{ json.ok({{err:String(e)}}); }} }})()",
        script
    );
    let cap = b.run_with(&src, RequestInfo::default()).await.unwrap();
    serde_json::from_slice::<Value>(&cap.body).unwrap()["data"].clone()
}

#[test]
fn as_i64_and_deser_defaults() {
    let a = json!(12);
    let b = json!("34");
    let c = json!("bad");
    let d = json!(true);
    assert_eq!(as_i64(Some(&a)), Some(12));
    assert_eq!(as_i64(Some(&b)), Some(34));
    assert_eq!(as_i64(Some(&c)), None);
    assert_eq!(as_i64(Some(&d)), None);
    let q: AuditQueryArgs = serde_json::from_value(json!({})).unwrap();
    assert_eq!(q.limit, 100);
}

#[tokio::test(flavor = "current_thread")]
async fn jobs_ops_skip_ttl_tenant_default_da_and_error_branches() {
    let empty = run_jobs(std::collections::HashMap::new(), "jobs.acquire({job:'j'})").await;
    assert!(
        empty["err"].as_str().unwrap_or("").contains("default"),
        "{empty}"
    );

    let da = SqlxAccessor::arc("sqlite::memory:").await.unwrap();
    let dbs = std::collections::HashMap::from([("default".to_string(), da)]);
    assert!(run_jobs(dbs.clone(), "jobs.acquire({job:''})").await["err"].is_string());
    assert!(
        run_jobs(
            dbs.clone(),
            &format!("jobs.acquire({{job:'j', tenant:'{}'}})", "x".repeat(130))
        )
        .await["err"]
            .is_string()
    );
    assert!(
        run_jobs(dbs.clone(), "jobs.acquire({job:'j', ttlMs: 999999999999})").await["err"]
            .is_string()
    );
    assert!(run_jobs(dbs.clone(), "jobs.check({job:'', fence:1})").await["err"].is_string());
    assert!(run_jobs(dbs.clone(), "jobs.audit({job:'j', event:''})").await["err"].is_string());
    assert!(
        run_jobs(
            dbs.clone(),
            &format!("jobs.audit({{job:'j', event:'{}'}})", "e".repeat(70))
        )
        .await["err"]
            .is_string()
    );

    let script = r#"(async () => {
      const a = await jobs.acquire({ job:'sk', owner:'A' });
      const sk = await jobs.acquire({ job:'sk', owner:'B', overlap:'skip' });
      const dflt = await jobs.acquire({ job:'dflt' });
      const aud = await jobs.audit({ job:'sk', event:'CUSTOM', detail:{x:2} });
      const q = await jobs.auditQuery({});
      return { a, sk, dflt, aud, q };
    })()"#;
    let r = run_jobs(dbs, script).await;
    assert_eq!(r["sk"]["skipped"], true, "{r}");
    assert_eq!(r["dflt"]["acquired"], true, "{r}");
    assert_eq!(r["aud"]["ok"], true, "{r}");
    assert!(r["q"]["events"].as_array().unwrap().len() >= 2, "{r}");
}
