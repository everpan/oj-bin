//! db JS 网关单测（InMemoryAccessor / sqlite 方言）：覆盖 catalog / listSchemas /
//! listDatabases / forSchema / query / exec 的成功与结构化错路径，不依赖真库。

use std::sync::Arc;

use serde_json::Value;

use super::runtime::{KillSwitch, RuntimePool, run_to_completion};
use super::{Bridge, InMemoryAccessor, InMemoryKV, ReqState, SchemaRegistry};

async fn run_db_js(src: &str) -> Value {
    let mut dbs = std::collections::HashMap::new();
    dbs.insert(
        "default".to_string(),
        Arc::new(InMemoryAccessor::new()) as _,
    );
    let bridge = Bridge::with_dbs(
        dbs,
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
    );
    let pool = RuntimePool::new(bridge.stable(), false, Arc::new(KillSwitch::default()));
    let mut rt = pool.checkout().await.unwrap();
    run_to_completion(&mut rt, "db_gateway.js", src.to_string())
        .await
        .unwrap();
    let op_state = super::runtime::op_state(&rt);
    let g = op_state.borrow();
    serde_json::from_slice(&g.borrow::<ReqState>().response.clone().unwrap()).unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn db_catalog_and_listing_error_paths() {
    let v = run_db_js(
        r#"(async () => {
          const errs = {};
          const steps = {
            unknownKind: () => db.catalog("nope"),
            forSchemaSqlite: () => db.forSchema("main").listTables(),
            forSchemaCatalogSqlite: () => db.forSchema("main").catalog("views"),
            unknownBackend: () => db("nope").listSchemas(),
            badSchema: () => db.forSchema("bad\0name").listColumns("t"),
          };
          for (const [k, fn] of Object.entries(steps)) {
            try { const r = await fn(); errs[k] = JSON.stringify(r); } catch (e) { errs[k] = String(e.message); }
          }
          const schemas = await db.listSchemas();
          const dbs = await db.listDatabases("sys");
          json.ok({ errs, schemas, dbs });
        })();"#,
    )
    .await;
    assert_eq!(v["code"], 0, "{v}");
    let d = &v["data"];
    assert!(
        d["errs"]["unknownKind"]
            .as_str()
            .unwrap()
            .contains("unknown kind")
    );
    assert!(
        d["errs"]["forSchemaSqlite"]
            .as_str()
            .unwrap()
            .contains("for_schema")
    );
    assert!(
        d["errs"]["forSchemaCatalogSqlite"]
            .as_str()
            .unwrap()
            .contains("for_schema")
    );
    assert!(d["errs"]["unknownBackend"].is_string());
    assert!(
        d["errs"]["badSchema"]
            .as_str()
            .unwrap()
            .contains("for_schema")
    );
    assert!(d["schemas"].is_array());
    assert!(d["dbs"].is_array());
}

#[tokio::test(flavor = "current_thread")]
async fn db_query_exec_and_unknown_backend() {
    let v = run_db_js(
        r#"(async () => {
          const r = await db.query("select 1 as x");
          const e = await db.exec("insert into t values (1)");
          let qerr = null;
          try { await db("nope").query("select 1"); } catch (ex) { qerr = String(ex.message); }
          let eerr = null;
          try { await db("nope").exec("delete from t"); } catch (ex) { eerr = String(ex.message); }
          json.ok({ r, e, qerr, eerr });
        })();"#,
    )
    .await;
    assert_eq!(v["code"], 0, "{v}");
    let d = &v["data"];
    assert!(d["r"].is_array());
    assert!(d["e"].is_number());
    assert!(!d["qerr"].as_str().unwrap().is_empty(), "{v}");
    assert!(!d["eerr"].as_str().unwrap().is_empty(), "{v}");
}
