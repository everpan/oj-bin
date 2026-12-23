//! db catalog / 内省 / 异步调用网关覆盖（无真库）：
//! ScriptedAccessor 按方言描述符应答所有 SQL，驱动 db_introspect.rs 与 db_query.rs
//! 的 MySQL DDL 探测、PG relkind 分派、L2 三件、queryBegin/execBegin/poll/take。

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use super::BridgeResult;
use super::db::{DataAccessor, Dialect, Row, sqlite_dialect_info};
use super::db_quota::ByteMeter;
use super::dialect_caps::{DialectCaps, DialectInfo, IdStrategy, PlaceholderStyle};
use super::runtime::{KillSwitch, RuntimePool, run_to_completion};
use super::{Bridge, InMemoryKV, ReqState, SchemaRegistry};

fn info(dialect: &str) -> &'static DialectInfo {
    static MYSQL: std::sync::OnceLock<DialectInfo> = std::sync::OnceLock::new();
    static PG: std::sync::OnceLock<DialectInfo> = std::sync::OnceLock::new();
    match dialect {
        "mysql" => MYSQL.get_or_init(|| {
            DialectInfo::new(
                "mysql",
                DialectCaps {
                    placeholder: PlaceholderStyle::Q,
                    id: IdStrategy::TwoStep,
                    stream: true,
                    cancel: false,
                },
            )
        }),
        "postgres" => PG.get_or_init(|| {
            DialectInfo::new(
                "postgres",
                DialectCaps {
                    placeholder: PlaceholderStyle::Dollar,
                    id: IdStrategy::Returning,
                    stream: true,
                    cancel: true,
                },
            )
        }),
        _ => sqlite_dialect_info(),
    }
}

struct ScriptedAccessor {
    dialect: String,
    rows: Arc<Vec<Row>>,
    fail: bool,
}

#[async_trait]
impl DataAccessor for ScriptedAccessor {
    fn dialect(&self) -> Dialect {
        match self.dialect.as_str() {
            "mysql" => Dialect::MySql,
            "postgres" => Dialect::Postgres,
            _ => Dialect::Sqlite,
        }
    }
    fn dialect_info(&self) -> &DialectInfo {
        info(&self.dialect)
    }
    async fn query_with_params(&self, _sql: &str, _params: &[Value]) -> BridgeResult<Vec<Row>> {
        if self.fail {
            return Err("scripted query failure".into());
        }
        Ok((*self.rows).clone())
    }
    async fn query_with_params_metered(
        &self,
        sql: &str,
        params: &[Value],
        meter: &mut ByteMeter,
    ) -> BridgeResult<Vec<Row>> {
        let rows = self.query_with_params(sql, params).await?;
        for r in &rows {
            meter.feed(r);
        }
        Ok(rows)
    }
    async fn exec_with_params(&self, _sql: &str, _params: &[Value]) -> BridgeResult<i64> {
        if self.fail {
            return Err("scripted exec failure".into());
        }
        Ok(3)
    }
}

async fn run_js(dialect: &str, rows: Vec<Row>, fail: bool, src: &str) -> Value {
    let mut dbs = std::collections::HashMap::new();
    dbs.insert(
        "default".to_string(),
        Arc::new(ScriptedAccessor {
            dialect: dialect.to_string(),
            rows: Arc::new(rows),
            fail,
        }) as Arc<dyn DataAccessor>,
    );
    let bridge = Bridge::with_dbs(
        dbs,
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
    );
    let pool = RuntimePool::new(bridge.stable(), false, Arc::new(KillSwitch::default()));
    let mut rt = pool.checkout().await.unwrap();
    run_to_completion(&mut rt, "db_catalog_gateway.js", src.to_string())
        .await
        .unwrap();
    let state = super::runtime::op_state(&rt);
    let g = state.borrow();
    serde_json::from_slice(&g.borrow::<ReqState>().response.clone().unwrap()).unwrap()
}

fn row(pairs: &[(&str, &str)]) -> Row {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
        .collect()
}

#[tokio::test(flavor = "current_thread")]
async fn mysql_catalog_ddl_probe_and_typed_show() {
    // MySQL DDL 先探测 object_type，再选 SHOW CREATE 动词。
    let v = run_js(
        "mysql",
        vec![row(&[("object_type", "VIEW")])],
        false,
        r#"(async () => {
          const ddl = await db.catalog("ddl", "v_users");
          const scoped = await db.catalog("ddl", "v_users", "app");
          const views = await db.catalog("views");
          const unsupported = await db.catalog("processlist", null, "app");
          json.ok({ ddl, scoped, views, unsupported });
        })();"#,
    )
    .await;
    assert_eq!(v["code"], 0, "{v}");
    let d = &v["data"];
    assert_eq!(d["ddl"]["dialect"], "mysql");
    assert_eq!(d["scoped"]["dialect"], "mysql");
    assert_eq!(d["views"]["dialect"], "mysql");
    assert!(
        d["unsupported"].is_null() || d["unsupported"].is_string() || d["unsupported"].is_object()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn postgres_ddl_dispatch_and_listing() {
    let rows = vec![
        row(&[
            ("relkind", "v"),
            ("name", "v_users"),
            ("definition", "select 1"),
        ]),
        row(&[("table_name", "users"), ("column_name", "id")]),
    ];
    let v = run_js(
        "postgres",
        rows,
        false,
        r#"(async () => {
          const ddl = await db.catalog("ddl", "v_users");
          const tables = await db.listTables("u");
          const schemas = await db.listSchemas();
          const dbs = await db.listDatabases("app");
          const columns = await db.listColumns("users");
          const indexes = await db.listIndexes("users");
          const fks = await db.listForeignKeys("users");
          json.ok({ ddl, tables, schemas, dbs, columns, indexes, fks });
        })();"#,
    )
    .await;
    assert_eq!(v["code"], 0, "{v}");
    let d = &v["data"];
    assert_eq!(d["ddl"]["dialect"], "postgres");
    assert!(d["tables"].is_array());
    assert!(d["schemas"].is_array());
    assert!(d["dbs"].is_array());
    assert!(d["columns"].is_array());
    assert!(d["indexes"].is_array());
    assert!(d["fks"].is_array());
}

/// PG DDL relkind=r 走 pg_stitch 5 查询拼装器（列/约束/索引/注释/分区键）。
#[tokio::test(flavor = "current_thread")]
async fn postgres_ddl_table_relkind_runs_stitch() {
    let rows = vec![
        row(&[("relkind", "r"), ("name", "users")]),
        row(&[
            ("column_name", "id"),
            ("data_type", "integer"),
            ("ordinal_position", "1"),
        ]),
        row(&[("conname", "pk_users"), ("contype", "p"), ("conkey", "id")]),
        row(&[
            ("indexname", "idx_users_id"),
            ("indexdef", "CREATE INDEX idx_users_id ON users(id)"),
        ]),
        row(&[("column_name", "id"), ("comment", "primary key")]),
        row(&[("comment", "users table")]),
        row(&[("def", "id")]),
    ];
    let v = run_js(
        "postgres",
        rows,
        false,
        r#"(async () => {
          const ddl = await db.catalog("ddl", "users", null, "public");
          const stitched = await db.catalog("ddl", "users");
          json.ok({ ddl, stitched });
        })();"#,
    )
    .await;
    assert_eq!(v["code"], 0, "{v}");
    assert_eq!(v["data"]["ddl"]["dialect"], "postgres");
    assert_eq!(v["data"]["stitched"]["dialect"], "postgres");
}

/// 查询失败路径：catalog / listTables / listColumns 返回结构化错，不走静默空。
#[tokio::test(flavor = "current_thread")]
async fn catalog_query_error_path_propagates() {
    let v = run_js(
        "mysql",
        vec![],
        true,
        r#"(async () => {
          const out = {};
          for (const [k, fn] of Object.entries({
            catalog: () => db.catalog("views"),
            tables: () => db.listTables(),
            columns: () => db.listColumns("users"),
          })) {
            try { out[k] = "OK:" + JSON.stringify(await fn()); }
            catch (e) { out[k] = String(e.message); }
          }
          json.ok(out);
        })();"#,
    )
    .await;
    assert_eq!(v["code"], 0, "{v}");
    let d = &v["data"];
    assert!(
        d["catalog"]
            .as_str()
            .unwrap()
            .contains("scripted query failure")
    );
    assert!(
        d["tables"]
            .as_str()
            .unwrap()
            .contains("scripted query failure")
    );
    assert!(
        d["columns"]
            .as_str()
            .unwrap()
            .contains("scripted query failure")
    );
}

/// db.queryBegin / execBegin / poll / queryTake / execTake 异步作业面 + 错误分支。
#[tokio::test(flavor = "current_thread")]
async fn db_async_begin_poll_take_paths() {
    let v = run_js(
        "sqlite",
        vec![row(&[("x", "1")])],
        false,
        r#"(async () => {
          const qb = await __ojCall.queryBegin("default", "select 1 as x", []);
          const qp = await __ojCall.poll(qb.executionId, 100);
          const qr = await __ojCall.queryTake(qb.executionId);
          const eb = await __ojCall.execBegin("default", "insert into t values (1)", []);
          const ep = await __ojCall.poll(eb.executionId, 100);
          const er = await __ojCall.execTake(eb.executionId);
          let takeErr = null;
          try { await __ojCall.queryTake("no-such-exec"); } catch (e) { takeErr = String(e.message); }
          let pollErr = null;
          try { await __ojCall.poll("no-such-exec", 10); } catch (e) { pollErr = String(e.message); }
          json.ok({ qb, qp, qr, eb, ep, er, takeErr, pollErr });
        })();"#,
    )
    .await;
    assert_eq!(v["code"], 0, "{v}");
    let d = &v["data"];
    assert!(d["qb"]["executionId"].is_string());
    assert!(d["qp"]["done"].is_boolean());
    assert_eq!(d["qr"].as_array().unwrap().len(), 1);
    assert!(d["eb"]["executionId"].is_string());
    assert_eq!(d["er"], 3);
    assert!(!d["takeErr"].as_str().unwrap().is_empty());
    assert!(!d["pollErr"].as_str().unwrap().is_empty());
}

/// serve 挂断联动（ReqState.req.cancel_token=Some）→ run_pool_query / run_pool_exec
/// 的 spawn + settle + meter_final 回传 + PoolOutcome::Err 全臂覆盖。
#[tokio::test(flavor = "current_thread")]
async fn db_cancel_token_pool_spawn_and_settle_paths() {
    async fn run_with_token(fail: bool, src: &str) -> Value {
        let mut dbs = std::collections::HashMap::new();
        dbs.insert(
            "default".to_string(),
            Arc::new(ScriptedAccessor {
                dialect: "sqlite".to_string(),
                rows: Arc::new(vec![row(&[("n", "42")])]),
                fail,
            }) as Arc<dyn DataAccessor>,
        );
        let bridge = Bridge::with_dbs(
            dbs,
            Arc::new(InMemoryKV::new()),
            SchemaRegistry::new(),
            false,
        );
        let pool = RuntimePool::new(bridge.stable(), false, Arc::new(KillSwitch::default()));
        let mut rt = pool.checkout().await.unwrap();
        {
            let state = super::runtime::op_state(&rt);
            state.borrow_mut().borrow_mut::<ReqState>().req.cancel_token = Some(4242);
        }
        run_to_completion(&mut rt, "db_cancel_token.js", src.to_string())
            .await
            .unwrap();
        let state = super::runtime::op_state(&rt);
        let g = state.borrow();
        serde_json::from_slice(&g.borrow::<ReqState>().response.clone().unwrap()).unwrap()
    }

    let v = run_with_token(
        false,
        r#"(async () => {
          const q = await db.query("SELECT 42 AS n");
          const e = await db.exec("INSERT INTO t VALUES (1)");
          json.ok({ q, e });
        })();"#,
    )
    .await;
    assert_eq!(v["code"], 0, "{v}");

    let v = run_with_token(
        true,
        r#"(async () => {
          const out = {};
          try { await db.query("SELECT 42"); } catch (err) { out.q = String(err.message); }
          try { await db.exec("INSERT INTO t VALUES (1)"); } catch (err) { out.e = String(err.message); }
          json.ok(out);
        })();"#,
    )
    .await;
    assert_eq!(v["code"], 0, "{v}");
    assert!(
        v["data"]["q"]
            .as_str()
            .unwrap()
            .contains("scripted query failure"),
        "{v}"
    );
    assert!(
        v["data"]["e"]
            .as_str()
            .unwrap()
            .contains("scripted exec failure"),
        "{v}"
    );
}
