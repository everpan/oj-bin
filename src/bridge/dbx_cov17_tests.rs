use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};

use super::BridgeResult;
use super::db::{DataAccessor, Dialect, Row, TxSession, sqlite_dialect_info};
use super::dialect_caps::{DialectCaps, DialectInfo, IdStrategy, PlaceholderStyle};
use super::{Bridge, Extras, InMemoryKV, SchemaRegistry};

fn info(d: &str) -> &'static DialectInfo {
    static PG: std::sync::OnceLock<DialectInfo> = std::sync::OnceLock::new();
    static MY: std::sync::OnceLock<DialectInfo> = std::sync::OnceLock::new();
    match d {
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
        "mysql" => MY.get_or_init(|| {
            DialectInfo::new(
                "mysql",
                DialectCaps {
                    placeholder: PlaceholderStyle::Q,
                    id: IdStrategy::TwoStep,
                    stream: true,
                    cancel: true,
                },
            )
        }),
        _ => sqlite_dialect_info(),
    }
}

struct CTx {
    d: String,
}

#[async_trait]
impl TxSession for CTx {
    async fn query(&self, _s: &str, _p: &[Value]) -> BridgeResult<Vec<Row>> {
        Ok(vec![])
    }
    async fn exec(&self, _s: &str, _p: &[Value]) -> BridgeResult<i64> {
        Ok(0)
    }
    async fn commit(&self) -> BridgeResult<()> {
        Ok(())
    }
    async fn rollback(&self) -> BridgeResult<()> {
        Ok(())
    }
    fn dialect_info(&self) -> &DialectInfo {
        info(&self.d)
    }
}

struct CAccessor {
    d: String,
    qfail: bool,
    efail: bool,
}

#[async_trait]
impl DataAccessor for CAccessor {
    fn dialect(&self) -> Dialect {
        match self.d.as_str() {
            "mysql" => Dialect::MySql,
            "postgres" => Dialect::Postgres,
            _ => Dialect::Sqlite,
        }
    }
    fn dialect_info(&self) -> &DialectInfo {
        info(&self.d)
    }
    async fn begin(&self) -> BridgeResult<Box<dyn TxSession>> {
        Ok(Box::new(CTx { d: self.d.clone() }))
    }
    async fn query_with_params(&self, sql: &str, params: &[Value]) -> BridgeResult<Vec<Row>> {
        if self.qfail {
            return Err("scripted catalog query failure".into());
        }
        if sql.contains("SLOW") {
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        }
        let last_s = params.last().and_then(|v| v.as_str()).unwrap_or("");
        if sql.contains("c.relkind::text AS relkind") {
            let rk = match last_s {
                "v_t" => Some("v"),
                "m_t" => Some("m"),
                "r_t" => Some("r"),
                "p_t" => Some("p"),
                "f_t" | "none_t" => Some("f"),
                _ => None,
            };
            return Ok(match rk {
                Some(k) => vec![json!({"relkind": k})],
                None => vec![],
            });
        }
        if sql.contains("pg_get_functiondef") {
            if last_s == "f_t" {
                return Ok(vec![
                    json!({"name":"f_t","ddl":"CREATE FUNCTION f_t() RETURNS int LANGUAGE sql AS 'SELECT 1'","object_type":"function"}),
                ]);
            }
            return Ok(vec![]);
        }
        if sql.contains("pg_get_viewdef") {
            return Ok(vec![json!({"name":"v_t","ddl":" SELECT 1; "})]);
        }
        if sql.contains("pg_get_partkeydef") {
            return Ok(vec![json!({"def":"RANGE (id)"})]);
        }
        if sql.contains("obj_description(c.oid") {
            return Ok(vec![json!({"comment":"table comment"})]);
        }
        if sql.contains("col_description(") {
            return Ok(vec![
                json!({"name":"id","comment":"col comment"}),
                json!({"name":"nocol","comment":null}),
            ]);
        }
        if sql.contains("pg_get_indexdef") {
            return Ok(vec![
                json!({"name":"ix1","definition":"CREATE INDEX ix1 ON t (id)"}),
            ]);
        }
        if sql.contains("con.conname") {
            return Ok(vec![
                json!({"name":"pk_t","type":"p","definition":"PRIMARY KEY (id)"}),
            ]);
        }
        if sql.contains("format_type(a.atttypid") {
            return Ok(vec![
                json!({"name":"id","native_type":"integer","not_null":true,"is_pk":true,"pos":1,"identity":"a","seq_name":"s1"}),
                json!({"name":"g","native_type":"int","not_null":false,"is_pk":false,"pos":2,"generated":"s","default":"(id + 1)"}),
                json!({"name":"i_d","native_type":"int","identity":"d","pos":3}),
                json!({"name":"........pg.dropped.1........","native_type":"int","pos":4}),
            ]);
        }
        if sql.contains("SELECT 'table' AS object_type") {
            let a = params.first().and_then(|v| v.as_str()).unwrap_or("");
            let ot = match a {
                "vw" => "view",
                "fn" => "function",
                "pr" => "procedure",
                "noprobe" => return Ok(vec![]),
                _ => "table",
            };
            return Ok(vec![json!({"object_type": ot})]);
        }
        if sql.starts_with("SHOW CREATE") {
            return Ok(vec![json!({
                "Table":"t1",
                "Create Table":"CREATE TABLE t1 (id int)",
                "Create View":"CREATE VIEW vw AS SELECT 1",
                "Create Function":"CREATE FUNCTION fn() RETURNS int RETURN 1",
                "Create Procedure":"CREATE PROCEDURE pr() SELECT 1"
            })]);
        }
        if sql.starts_with("SELECT name FROM sqlite_master") {
            return Ok(vec![json!({"name":"alpha"}), json!({"name":"beta"})]);
        }
        Ok(vec![
            json!({"name":"public","table_name":"public","owner":"postgres","is_default":true}),
            json!({"name":"app","table_name":"app","owner":"postgres","is_default":false}),
        ])
    }
    async fn exec_with_params(&self, sql: &str, _params: &[Value]) -> BridgeResult<i64> {
        if self.efail {
            return Err("scripted exec failure".into());
        }
        if sql.contains("SLOW") {
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        }
        Ok(3)
    }
}

fn make_bridge(d: &str, qfail: bool, efail: bool) -> Bridge {
    let reg = SchemaRegistry::new().table("t", &["id"], &["id", "name"]);
    let acc = Arc::new(CAccessor {
        d: d.to_string(),
        qfail,
        efail,
    });
    Bridge::with_dbs_and_loader(
        HashMap::from([("default".to_string(), acc as Arc<dyn DataAccessor>)]),
        Arc::new(InMemoryKV::new()),
        reg,
        false,
        None,
        Extras::default(),
    )
}

async fn run_ok(b: &Bridge, script: &str) -> Value {
    let cap = b.run_with(script, Default::default()).await.unwrap();
    let v: Value = serde_json::from_slice(&cap.body).unwrap();
    assert_eq!(v["code"], 0, "script failed: {v} script={script}");
    v["data"].clone()
}

#[tokio::test(flavor = "current_thread")]
async fn introspect_pg_catalog_ddl_dispatch_all_routes() {
    let b = make_bridge("postgres", false, false);
    let out = run_ok(
        &b,
        r#"(async () => {
          const ops = Deno.core.ops;
          const call = async (fn) => { try { return { ok: await fn() }; } catch (e) { return { err: String(e.message ?? e), cap: e.data && e.data.capability }; } };
          const r = {};
          r.kinds = {};
          for (const k of ["views","routines","sequences","comment","constraints","stats","processlist","users","roles","triggers"]) {
            r.kinds[k] = await call(() => ops.op_db_catalog("default", k, "t1", null));
          }
          r.procScope = await call(() => ops.op_db_catalog("default", "processlist", null, "public"));
          r.badTable1 = await call(() => ops.op_db_catalog("default", "comment", "bad\u0001", null));
          r.badTable2 = await call(() => ops.op_db_catalog("default", "comment", "x".repeat(129), null));
          r.scopeEmpty = await call(() => ops.op_db_catalog("default", "views", null, "bad\u0001"));
          r.scopeLong = await call(() => ops.op_db_catalog("default", "views", null, "x".repeat(129)));
          r.viewsScoped = await call(() => ops.op_db_catalog("default", "views", null, "public"));
          r.ddl = {};
          for (const t of ["v_t","m_t","r_t","p_t","f_t","none_t","missing_t","bad\u0001"]) {
            r.ddl[t] = await call(() => ops.op_db_catalog("default", "ddl", t, null));
          }
          r.ddlScopedTable = await call(() => ops.op_db_catalog("default", "ddl", "r_t", "public"));
          r.ddlScopedBadScope = await call(() => ops.op_db_catalog("default", "ddl", "r_t", "bad\u0001"));
          r.unknown = await call(() => ops.op_db_catalog("default", "nope", null, null));
          return json.ok(r);
        })().catch(e => json.fail(500, String(e)));"#,
    )
    .await;
    assert!(out["kinds"]["views"]["ok"].is_object(), "{out}");
    assert!(out["procScope"]["err"].is_string(), "{out}");
    assert_eq!(out["badTable1"]["ok"]["items"], json!([]), "{out}");
    assert_eq!(out["badTable2"]["ok"]["items"], json!([]), "{out}");
    assert_eq!(out["scopeEmpty"]["ok"]["items"], json!([]), "{out}");
    for t in ["v_t", "m_t", "r_t", "p_t", "f_t"] {
        assert!(
            out["ddl"][t]["ok"]["items"]
                .as_array()
                .is_some_and(|a| !a.is_empty()),
            "ddl {t} should have items: {out}"
        );
    }
    assert_eq!(out["ddl"]["none_t"]["ok"]["items"], json!([]), "{out}");
    assert_eq!(out["ddl"]["missing_t"]["ok"]["items"], json!([]), "{out}");
    assert!(out["unknown"]["err"].is_string(), "{out}");
}

#[tokio::test(flavor = "current_thread")]
async fn introspect_mysql_ddl_probe_and_show_variants() {
    let b = make_bridge("mysql", false, false);
    let out = run_ok(
        &b,
        r#"(async () => {
          const ops = Deno.core.ops;
          const call = async (fn) => { try { return { ok: await fn() }; } catch (e) { return { err: String(e.message ?? e) }; } };
          const r = {};
          r.ddl = {};
          for (const t of ["vw","fn","pr","tb","noprobe","bad-name"]) {
            r.ddl[t] = await call(() => ops.op_db_catalog("default", "ddl", t, null));
          }
          r.scopedOk = await call(() => ops.op_db_catalog("default", "ddl", "vw", "mydb"));
          r.scopedBad = await call(() => ops.op_db_catalog("default", "ddl", "vw", "bad-name"));
          r.ddlProcessScope = await call(() => ops.op_db_catalog("default", "processlist", null, "mydb"));
          r.mysqlViews = await call(() => ops.op_db_catalog("default", "views", null, null));
          r.mysqlConstraints = await call(() => ops.op_db_catalog("default", "constraints", "t1", null));
          r.schemas = await call(() => ops.op_db_list_schemas("default", null));
          r.schemasPrefix = await call(() => ops.op_db_list_schemas("default", "pub"));
          r.schemasNoHit = await call(() => ops.op_db_list_databases("default", "zzz"));
          r.tablesScopeBad = await call(() => ops.op_db_list_tables("default", null, "bad\u0001"));
          r.tablesScopeOk = await call(() => ops.op_db_list_tables("default", null, "mydb"));
          r.listColsBadScope = await call(() => ops.op_db_list_columns("default", "t1", "bad\u0001"));
          return json.ok(r);
        })().catch(e => json.fail(500, String(e)));"#,
    )
    .await;
    for t in ["vw", "fn", "pr", "tb", "noprobe"] {
        assert!(out["ddl"][t]["ok"].is_object(), "ddl {t}: {out}");
    }
    assert!(out["ddl"]["bad-name"]["err"].is_string(), "{out}");
    assert!(out["scopedOk"]["ok"].is_object(), "{out}");
    assert!(out["scopedBad"]["err"].is_string(), "{out}");
    assert_eq!(out["schemas"]["ok"].as_array().unwrap().len(), 2);
    assert_eq!(out["schemasPrefix"]["ok"].as_array().unwrap().len(), 1);
    assert_eq!(out["schemasNoHit"]["ok"].as_array().unwrap().len(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn introspect_sqlite_and_error_branches() {
    let b = make_bridge("sqlite", false, false);
    let out = run_ok(
        &b,
        r#"(async () => {
          const ops = Deno.core.ops;
          const call = async (fn) => { try { return { ok: await fn() }; } catch (e) { return { err: String(e.message ?? e) }; } };
          return json.ok({
            schemas: await call(() => ops.op_db_list_schemas("default", null)),
            schemasP: await call(() => ops.op_db_list_databases("default", "al")),
            tblScope: await call(() => ops.op_db_list_tables("default", null, "main")),
            colsDot: await call(() => ops.op_db_list_columns("default", "a.b", null)),
            colsOk: await call(() => ops.op_db_list_columns("default", "t1", null)),
            idxOk: await call(() => ops.op_db_list_indexes("default", "t1", null)),
            fkOk: await call(() => ops.op_db_list_foreign_keys("default", "t1", null)),
            tables: await call(() => ops.op_db_list_tables("default", "al", null)),
            sqliteDdl: await call(() => ops.op_db_catalog("default", "ddl", "t1", null)),
            sqliteCatalogBadScope: await call(() => ops.op_db_catalog("default", "views", null, "s")),
          });
        })().catch(e => json.fail(500, String(e)));"#,
    )
    .await;
    assert!(out["schemas"]["ok"].is_array(), "{out}");
    assert_eq!(out["colsDot"]["ok"], json!([]), "{out}");
    assert!(out["tblScope"]["err"].is_string(), "{out}");
    assert!(out["sqliteCatalogBadScope"]["err"].is_string(), "{out}");

    let bf = make_bridge("postgres", true, false);
    let errs = run_ok(
        &bf,
        r#"(async () => {
          const ops = Deno.core.ops;
          const call = async (fn) => { try { await fn(); return "NO_ERR"; } catch (e) { return "ERR"; } };
          return json.ok({
            cat: await call(() => ops.op_db_catalog("default", "views", null, null)),
            ddlProbe: await call(() => ops.op_db_catalog("default", "ddl", "v_t", null)),
            schemas: await call(() => ops.op_db_list_schemas("default", null)),
            tables: await call(() => ops.op_db_list_tables("default", null, null)),
            cols: await call(() => ops.op_db_list_columns("default", "t1", null)),
            idx: await call(() => ops.op_db_list_indexes("default", "t1", null)),
            fks: await call(() => ops.op_db_list_foreign_keys("default", "t1", null)),
          });
        })().catch(e => json.fail(500, String(e)));"#,
    )
    .await;
    for k in ["cat", "ddlProbe", "schemas", "tables", "cols", "idx", "fks"] {
        assert_eq!(errs[k], "ERR", "{k}: {errs}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn db_query_exec_begin_poll_take_lifecycle_and_errors() {
    let b = make_bridge("postgres", false, false);
    let out = run_ok(
        &b,
        r#"(async () => {
          const c = globalThis.__ojCall;
          const waitDone = async (id) => {
            for (let i = 0; i < 60; i++) {
              const p = await c.poll(id, 200);
              if (p.done) return p;
            }
            throw new Error("poll deadline");
          };
          const tryP = async (p) => { try { return { ok: await p }; } catch (e) { return { err: String(e.message ?? e) }; } };
          const r = {};

          const q1 = await c.queryBegin("default", "SELECT 1 AS id", [], null);
          await waitDone(q1.executionId);
          r.q1 = await tryP(c.queryTake(q1.executionId));
          r.q1Again = await tryP(c.queryTake(q1.executionId));
          r.pollGone = await tryP(c.poll(q1.executionId, 0));

          const e1 = await c.execBegin("default", "UPDATE t SET name = 'x'", [], null);
          await waitDone(e1.executionId);
          r.e1 = await tryP(c.execTake(e1.executionId));

          const x1 = await c.queryBegin("default", "SELECT 1", null, null);
          await waitDone(x1.executionId);
          r.crossQueryOnExecTake = await tryP(c.execTake(x1.executionId));
          const x2 = await c.execBegin("default", "DELETE FROM t", [], null);
          await waitDone(x2.executionId);
          r.crossExecOnQueryTake = await tryP(c.queryTake(x2.executionId));

          const s1 = await c.queryBegin("default", "SELECT SLOW", [], null);
          r.earlyTake = await tryP(c.queryTake(s1.executionId));
          r.shortPoll = await tryP(c.poll(s1.executionId, 5));
          await waitDone(s1.executionId);
          r.slowTake = await tryP(c.queryTake(s1.executionId));

          const t1 = await c.queryBegin("default", "SELECT SLOW", [], { timeoutMs: 10 });
          await waitDone(t1.executionId);
          r.timeoutQuery = await tryP(c.queryTake(t1.executionId));
          const t2 = await c.execBegin("default", "UPDATE SLOW", [], { timeoutMs: 10 });
          await waitDone(t2.executionId);
          r.timeoutExec = await tryP(c.execTake(t2.executionId));
          return json.ok(r);
        })().catch(e => json.fail(500, String(e)));"#,
    )
    .await;
    assert!(!out["q1"]["ok"].as_array().unwrap().is_empty(), "{out}");
    assert!(out["q1Again"]["err"].is_string(), "{out}");
    assert!(out["pollGone"]["err"].is_string(), "{out}");
    assert_eq!(out["e1"]["ok"], 3, "{out}");
    assert!(out["crossQueryOnExecTake"]["err"].is_string(), "{out}");
    assert!(out["crossExecOnQueryTake"]["err"].is_string(), "{out}");
    assert!(out["earlyTake"]["err"].is_string(), "{out}");
    assert_eq!(out["shortPoll"]["ok"]["done"], false, "{out}");
    assert!(out["slowTake"]["ok"].is_array(), "{out}");

    let bq = make_bridge("postgres", true, true);
    let out2 = run_ok(
        &bq,
        r#"(async () => {
          const c = globalThis.__ojCall;
          const waitDone = async (id) => {
            for (let i = 0; i < 60; i++) {
              const p = await c.poll(id, 200);
              if (p.done) return p;
            }
            throw new Error("poll deadline");
          };
          const tryP = async (p) => { try { return { ok: await p }; } catch (e) { return { err: String(e.message ?? e) }; } };
          const q = await c.queryBegin("default", "SELECT 1", [], null);
          await waitDone(q.executionId);
          const e = await c.execBegin("default", "UPDATE t SET a=1", [], null);
          await waitDone(e.executionId);
          return json.ok({ qe: await tryP(c.queryTake(q.executionId)), ee: await tryP(c.execTake(e.executionId)) });
        })().catch(e => json.fail(500, String(e)));"#,
    )
    .await;
    assert!(out2["qe"]["err"].is_string(), "{out2}");
    assert!(out2["ee"]["err"].is_string(), "{out2}");
}

#[tokio::test(flavor = "current_thread")]
async fn query_sql_op_and_nested_tenant_guard_coverage() {
    let b = make_bridge("postgres", false, false);
    let out = run_ok(
        &b,
        r#"(async () => {
          const ops = Deno.core.ops;
          const call = (req) => { try { return { ok: ops.op_db_query_sql(req) }; } catch (e) { return { err: String(e.message ?? e) }; } };
          const sub = { table: "t", columns: ["id"] };
          const r = {};
          r.plain = call({ table: "t", verb: "select", columns: ["id"], conditions: [{ field: "id", op: "in", subquery: sub }] });
          for (const op of ["eq","ne","gt","gte","lt","lte","like","isnull"]) {
            r["sub_" + op] = call({ table: "t", verb: "select", conditions: [{ field: "id", op, subquery: sub }] });
          }
          r.bothValSub = call({ table: "t", verb: "select", conditions: [{ field: "id", op: "in", value: [1], subquery: sub }] });
          r.havingSub = call({ table: "t", verb: "select", columns: [{ fn: "count", field: "id", as: "cnt" }], having: { field: "id", op: "gt", subquery: sub } });
          r.havingUnknownCol = call({ table: "t", having: { field: "no_such_col_xyz", op: "gt", value: 1 } });
          r.havingExists = call({ table: "t", verb: "select", having: { exists: sub } });
          r.nestedTenant = {};
          r.nestedTenant.cond = call({ table: "t", tenant_id: "top", conditions: [{ and: [{ field: "id", op: "in", subquery: { table: "t", columns: ["id"], tenant_id: "other" } }] }] });
          r.nestedTenant.not = call({ table: "t", conditions: [{ not: { exists: { table: "t", tenant_id: "other" } } }] });
          r.nestedTenant.having = call({ table: "t", having: { or: [{ field: "id", op: "in", subquery: { table: "t", tenant_id: "other" } }] } });
          r.nestedTenant.case = call({ table: "t", columns: [{ case: { when: [{ cond: { exists: { table: "t", tenant_id: "other" } }, then: 1 }] }, as: "c" }] });
          r.nestedTenant.union = call({ table: "t", unions: [{ kind: "all", query: { table: "t", tenant_id: "other" } }] });
          r.nestedTenant.cte = call({ table: "t", with: [{ name: "c", columns: ["id"], query: { table: "t", tenant_id: "other" } }] });
          r.nestedTenant.ifs = call({ table: "t", verb: "insert", insert_cols: ["id"], from_select: { table: "t", columns: ["id"], tenant_id: "other" } });
          return json.ok(r);
        })().catch(e => json.fail(500, String(e)));"#,
    )
    .await;
    assert!(out["plain"]["ok"]["sql"].is_string(), "{out}");
    for op in ["eq", "ne", "gt", "gte", "lt", "lte"] {
        assert!(
            out[format!("sub_{op}")]["ok"]["sql"].is_string(),
            "{op}: {out}"
        );
    }
    assert!(out["sub_like"]["err"].is_string(), "{out}");
    assert!(out["sub_isnull"]["err"].is_string(), "{out}");
    assert!(out["bothValSub"]["err"].is_string(), "{out}");
    assert!(out["havingSub"]["ok"]["sql"].is_string(), "{out}");
    assert!(out["havingExists"]["ok"]["sql"].is_string(), "{out}");
    assert!(out["havingUnknownCol"]["err"].is_string(), "{out}");
    for k in ["cond", "not", "having", "case", "union", "cte", "ifs"] {
        assert!(out["nestedTenant"][k]["err"].is_string(), "{k}: {out}");
    }
}
