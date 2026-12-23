use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};

use super::BridgeResult;
use super::db::{DataAccessor, Dialect, Row, TxSession, sqlite_dialect_info};
use super::db_ddl::{ddl_diff, unsupported_capability_from_spec};
use super::db_explain::{normalize_mysql_plan, normalize_pg_text_plan};
use super::dialect_caps::{DialectCaps, DialectInfo, IdStrategy, PlaceholderStyle};
use super::runtime::{KillSwitch, RuntimePool, run_to_completion};
use super::{Bridge, InMemoryKV, ReqState, SchemaRegistry};

fn info(d: &str) -> &'static DialectInfo {
    static PG: std::sync::OnceLock<DialectInfo> = std::sync::OnceLock::new();
    static MY: std::sync::OnceLock<DialectInfo> = std::sync::OnceLock::new();
    static JB: std::sync::OnceLock<DialectInfo> = std::sync::OnceLock::new();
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
        "jdbc" => JB.get_or_init(|| {
            DialectInfo::new(
                "jdbc",
                DialectCaps {
                    placeholder: PlaceholderStyle::Q,
                    id: IdStrategy::None,
                    stream: false,
                    cancel: false,
                },
            )
        }),
        _ => sqlite_dialect_info(),
    }
}

struct XTx {
    d: String,
}
#[async_trait]
impl TxSession for XTx {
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

struct XAccessor {
    d: String,
    rows: Vec<Row>,
    qfail: bool,
}

#[async_trait]
impl DataAccessor for XAccessor {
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
        Ok(Box::new(XTx { d: self.d.clone() }))
    }
    async fn query_with_params(&self, _sql: &str, _params: &[Value]) -> BridgeResult<Vec<Row>> {
        if self.qfail {
            Err("scripted query failure".into())
        } else {
            Ok(self.rows.clone())
        }
    }
    async fn exec_with_params(&self, _sql: &str, _params: &[Value]) -> BridgeResult<i64> {
        Ok(1)
    }
}

async fn run_with(rows: Vec<Row>, d: &str, src: &str) -> Value {
    let mut dbs = HashMap::new();
    dbs.insert(
        "default".to_string(),
        Arc::new(XAccessor {
            d: d.to_string(),
            rows,
            qfail: false,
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
    run_to_completion(&mut rt, "dbx_extra.js", src.to_string())
        .await
        .unwrap();
    let state = super::runtime::op_state(&rt);
    let g = state.borrow();
    serde_json::from_slice(&g.borrow::<ReqState>().response.clone().unwrap()).unwrap()
}

#[test]
fn explain_pure_pg_and_mysql_normalizers_deep_branches() {
    // 空/仅尾部统计行 -> 空 PlanNode
    let empty = normalize_pg_text_plan("Planning Time: 0.01 ms\nExecution Time: 0.02 ms\n");
    assert_eq!(empty["operation"], "unknown");
    // 多层级、畸形缩进（stack.last < indent 分支）、附属行合并、using 无 on、Index Scan 裸 on、非 Scan 裸 on、无 cost 节点
    let pg = concat!(
        "HashAggregate  (cost=10.00..12.50 rows=2.5 width=16)\n",
        "  Group Key: tag\n",
        "  ->  Hash Join  (cost=1.00..9.00 rows=20 width=20)\n",
        "        Hash Cond: (a.id = b.id)\n",
        "        ->  Seq Scan on a  (cost=0.00..3.00 rows=10 width=8)\n",
        "              Filter: (x > 1)\n",
        "        ->  Index Scan using idx_b on b  (cost=0.15..5.00 rows=1 width=12)\n",
        "                    ->  Bitmap Index Scan on idx_c  (cost=0.00..0.50 rows=4 width=0)\n",
        "        Index Scan on odd_name\n",
        "              ->  Materialize\n",
        "Planning Time: 0.123 ms\n",
        "Query Identifier: 42\n",
        "Execution Time: 0.5 ms\n"
    );
    let tree = normalize_pg_text_plan(pg);
    assert_eq!(tree["category"], "aggregate");
    assert!(tree["cost"]["total"].as_f64().unwrap() > 12.0);
    assert_eq!(tree["rowsEstimate"], json!(2.5));
    assert_eq!(tree["children"].as_array().unwrap().len(), 1);
    // 遍历所有子树确保部分字段形态符合预期
    fn walk(v: &Value, n: &mut usize) {
        *n += 1;
        if let Some(ch) = v["children"].as_array() {
            for c in ch {
                walk(c, n);
            }
        }
    }
    let mut cnt = 0;
    walk(&tree, &mut cnt);
    assert!(cnt >= 6, "expected multiple nodes, got {cnt}");

    // MySQL：覆盖 14 容器键中的数组/对象/透明数组/nested_loop/table 叶子与 extra_parts
    let mplan = json!({
        "query_block": {
            "select_id": 1,
            "cost_info": {"query_cost": "12.34"},
            "nested_loop": [
                {"table": {"table_name": "t1", "access_type": "ALL", "rows_produced_per_join": 100, "cost_info": {"prefix_cost": "10.5"}, "used_key_parts": ["a", "b"], "ref": ["db.c"], "filtered": "50.00", "attached_condition": "t1.x = 1"}},
                {"table": {"table_name": "t2", "access_type": "ref", "key": "k2", "cost_info": {"prefix_cost": "bad"}}},
                {"query_block": {"ordering_operation": {"table": {"table_name": "t3"}}}},
                {"container_direct": 1, "table_name": "via_table_field"}
            ],
            "grouping_operation": {
                "table": {"table_name": "gt", "access_type": "index"}
            },
            "union_result": {"query_specifications": [{"query_block": {"table": {"table_name": "u1"}}}, {"bare": 1}]},
            "materialized_from_subquery": {"table_name": "mt", "cost_info": {"prefix_cost": "2.5"}},
            "shared_materialized_from_subquery": {"table_name": "smt"},
            "attached_subqueries": [{"table": {"table_name": "as1"}}],
            "buffered_attached_subqueries": [{"table": {"table_name": "bs1"}}],
            "select_list_subqueries": [{"table": {"table_name": "ss1"}}],
            "having_subqueries": [{"table": {"table_name": "hs1"}}],
            "duplicates_removal": {"table": {"table_name": "dup"}}
        }
    });
    let mt = normalize_mysql_plan(&mplan);
    assert!(mt["children"].as_array().unwrap().len() >= 5);
    let leaf = &mt["children"][0]["children"][0];
    assert_eq!(leaf["accessPath"], Value::Null);
    assert!(mt.to_string().contains("used_key_parts: a, b"));
    // 无 query_block -> empty_node
    assert_eq!(normalize_mysql_plan(&json!({}))["operation"], "query_block");
}

#[test]
fn ddl_diff_objects_and_capabilities_and_named_dims() {
    // 非表对象：view/index/sequence/routine/trigger 全分支
    for d in [Dialect::Postgres, Dialect::MySql] {
        // view create / drop / diff 变更 / diff 无变化
        let v_create = json!({"objectType": "view", "name": "v1", "schema": "public", "from": null, "to": {"definition": "select 1 as x"}});
        assert!(
            ddl_diff(d, &v_create).unwrap()["statements"][0]
                .as_str()
                .unwrap()
                .contains("v1")
        );
        let v_drop = json!({"objectType": "view", "name": "v1", "from": {"definition": "select 1"}, "to": null});
        assert!(ddl_diff(d, &v_drop).is_ok());
        let v_diff = json!({"objectType": "view", "name": "v1", "from": {"definition": "select 1"}, "to": {"definition": "select 2"}});
        assert!(
            ddl_diff(d, &v_diff).unwrap()["statements"][0]
                .as_str()
                .unwrap()
                .contains("v1")
        );
        let v_same = json!({"objectType": "view", "name": "v1", "from": {"definition": "select 1"}, "to": {"definition": "select 1"}});
        assert_eq!(
            ddl_diff(d, &v_same).unwrap()["statements"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        // view 非 string definition
        assert!(
            ddl_diff(
                d,
                &json!({"objectType": "view", "name": "v1", "from": null, "to": {"definition": 5}})
            )
            .is_err()
        );

        // index drop：mysql 需要 table，pg 不需要
        let i_drop_pg = json!({"objectType": "index", "name": "ix", "from": {}, "to": null});
        assert_eq!(ddl_diff(d, &i_drop_pg).is_ok(), d == Dialect::Postgres);
        let i_drop_my =
            json!({"objectType": "index", "name": "ix", "from": {"table": "t"}, "to": null});
        assert!(ddl_diff(d, &i_drop_my).is_ok());
        // index create 无 definition / 非 table diff
        assert!(
            ddl_diff(
                d,
                &json!({"objectType": "index", "name": "ix", "from": null, "to": {}})
            )
            .is_err()
        );
        assert!(
            ddl_diff(
                d,
                &json!({"objectType": "index", "name": "ix", "from": {"a": 1}, "to": {"b": 2}})
            )
            .is_err()
        );

        // sequence：mysql drop 拒绝，pg 支持；mysql create 允许（definition 为整条语句）
        let s_drop = json!({"objectType": "sequence", "name": "sq", "from": {}, "to": null});
        assert_eq!(ddl_diff(d, &s_drop).is_ok(), d == Dialect::Postgres);
        assert!(ddl_diff(d, &json!({"objectType": "sequence", "name": "sq", "from": null, "to": {"definition": "CREATE SEQUENCE sq"}})).is_ok());

        // routine：procedure/function/None/未知类型；pg 需要 args，mysql 裸名；mysql 带 args 也走裸名分支
        for (rt, expect_ok) in [("procedure", true), ("function", true)] {
            let r = json!({"objectType": "routine", "name": "f1", "from": {"type": rt, "args": "int"}, "to": null});
            assert_eq!(ddl_diff(d, &r).is_ok(), expect_ok);
        }
        assert_eq!(
            ddl_diff(
                d,
                &json!({"objectType": "routine", "name": "f1", "from": {}, "to": null})
            )
            .is_ok(),
            d == Dialect::MySql
        );
        assert!(ddl_diff(d, &json!({"objectType": "routine", "name": "f1", "from": {"type": "weird"}, "to": null})).is_err());
        if d == Dialect::Postgres {
            assert!(ddl_diff(d, &json!({"objectType": "routine", "name": "f1", "from": {"type": "function"}, "to": null})).is_err());
        }
        // trigger drop
        assert!(
            ddl_diff(
                d,
                &json!({"objectType": "trigger", "name": "tg", "from": {}, "to": null})
            )
            .is_ok()
        );
        // both null
        assert!(
            ddl_diff(
                d,
                &json!({"objectType": "trigger", "name": "tg", "from": null, "to": null})
            )
            .is_err()
        );
        // missing name
        assert!(ddl_diff(d, &json!({"objectType": "view"})).is_err());
    }
    assert!(
        ddl_diff(
            Dialect::Postgres,
            &json!({"objectType": "weird", "name": "x"})
        )
        .is_err()
    );

    // unsupported_capability_from_spec 各分支：非 table、create/drop 忽略、options 非对象放行、partition 变化、options Null 规范化
    assert!(
        unsupported_capability_from_spec(Dialect::Postgres, &json!({"objectType": "view"}))
            .is_none()
    );
    assert!(
        unsupported_capability_from_spec(
            Dialect::Postgres,
            &json!({"objectType": "table", "from": null, "to": {"partitionBy": "p"}})
        )
        .is_none()
    );
    assert!(
        unsupported_capability_from_spec(
            Dialect::Postgres,
            &json!({"objectType": "table", "from": {"options": 1}, "to": {"options": {}}})
        )
        .is_none()
    );
    assert_eq!(
        unsupported_capability_from_spec(
            Dialect::Postgres,
            &json!({"objectType": "table", "from": {"partitionBy": "a"}, "to": {"partitionBy": "b"}})
        ),
        Some("ddl_diff_partition")
    );
    assert_eq!(
        unsupported_capability_from_spec(
            Dialect::Postgres,
            &json!({"objectType": "table", "from": {"options": {"engine": "a"}}, "to": {"options": {"engine": "b"}}})
        ),
        Some("ddl_diff_table_options")
    );
    assert!(
        unsupported_capability_from_spec(
            Dialect::Postgres,
            &json!({"objectType": "table", "from": {"options": {"c": null}}, "to": {}})
        )
        .is_some()
    );
    assert!(
        unsupported_capability_from_spec(
            Dialect::Postgres,
            &json!({"objectType": "table", "from": {"options": {"c": null}}, "to": {"options": {}}})
        )
        .is_none()
    );

    // table create 带 constraints / unique index / fk（覆盖 770-800 建表索引分支）与 alter previousName + named_dim_diff 变更
    let create_full = json!({
        "objectType": "table", "name": "t_new", "previousName": "ignored_on_create", "from": null,
        "to": {
            "columns": [{"name": "id", "nativeType": "int4"}, {"name": "uid", "nativeType": "int4"}],
            "constraints": [{"name": "pk_t", "type": "pk", "definition": "PRIMARY KEY (id)"}],
            "indexes": [{"name": "ix_uid", "columns": ["uid"], "unique": true}, {"name": "ix_noname_cols"}],
            "foreignKeys": [{"name": "fk_u", "columns": ["uid"], "refTable": "u", "refColumns": ["id"]}]
        }
    });
    let c_pg = ddl_diff(Dialect::Postgres, &create_full);
    assert!(c_pg.is_ok(), "{c_pg:?}");

    let from_s = json!({
        "columns": [{"name": "id", "nativeType": "int4", "nullable": false}],
        "constraints": [{"name": "c1", "type": "ck", "definition": "CHECK (id > 0)"}, {"name": "c_old", "type": "ck", "definition": "CHECK (id < 10)"}],
        "indexes": [{"name": "ix1", "columns": ["id"], "unique": false}],
        "foreignKeys": [{"name": "fk1", "refTable": "u1", "columns": ["id"], "refColumns": ["id"]}]
    });
    let to_s = json!({
        "columns": [{"name": "id", "nativeType": "int8", "nullable": true}],
        "constraints": [{"name": "c1", "type": "ck", "definition": "CHECK (id >= 0)"}, {"name": "c_new", "type": "ck", "definition": "CHECK (id < 99)"}],
        "indexes": [{"name": "ix1", "columns": ["id", "name"], "unique": true}],
        "foreignKeys": [{"name": "fk1", "refTable": "u2", "columns": ["id"], "refColumns": ["id"]}]
    });
    for d in [Dialect::Postgres, Dialect::MySql] {
        let mut alt = json!({"objectType": "table", "schema": "s1", "name": "t2", "previousName": "t1", "from": from_s, "to": to_s});
        let r = ddl_diff(d, &alt);
        assert!(r.is_ok(), "{r:?}");
        let js = serde_json::to_string(&r.unwrap()).unwrap();
        assert!(js.contains("c1") && js.contains("ix1"));
        // mysql identity 拒绝
        if d == Dialect::MySql {
            let id_bad = json!({"objectType": "table", "name": "t", "from": null, "to": {"columns": [{"name": "id", "nativeType": "int", "identity": "ALWAYS"}]}});
            assert!(ddl_diff(d, &id_bad).is_err());
        }
        // options 非对象 / options 值非字符串 / options 语句体注入拒绝
        alt = json!({"objectType": "table", "name": "t", "from": {"options": []}, "to": {"columns": [{"name": "id", "nativeType": "int"}]}});
        assert!(ddl_diff(d, &alt).is_err());
        alt = json!({"objectType": "table", "name": "t", "from": null, "to": {"columns": [{"name": "id", "nativeType": "int"}], "options": {"engine": 5}}});
        assert!(ddl_diff(d, &alt).is_err());
        // table to null 拒绝 / missing to / missing name / bad schema
        assert!(
            ddl_diff(
                d,
                &json!({"objectType": "table", "name": "t", "from": null, "to": null})
            )
            .is_err()
        );
        assert!(ddl_diff(d, &json!({"objectType": "table", "name": "t"})).is_err());
        assert!(ddl_diff(d, &json!({"objectType": "table", "to": {}})).is_err());
        assert!(ddl_diff(d, &json!({"objectType": "table", "name": "t", "schema": "bad;drop", "from": null, "to": {"columns": []}})).is_ok());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn db_explain_op_pg_mysql_sqlite_and_ddl_diff_op_boundary() {
    let pg_rows = vec![
        json!({"q": "Seq Scan on public.users  (cost=0.00..15.00 rows=50 width=12)"}),
        json!({"q": "  Filter: (active = true)"}),
        json!({"q": "Planning Time: 0.05 ms"}),
    ];
    let out = run_with(pg_rows, "postgres", r#"(async () => {
      const ops = Deno.core.ops;
      const ok = await ops.op_db_explain("default", "SELECT * FROM users WHERE id = ?", [1], null);
      const pre = await ops.op_db_explain("default", "EXPLAIN (FORMAT JSON) SELECT 1", null, null);
      const pre2 = await ops.op_db_explain("default", "  explain format=json SELECT 1", null, null);
      const pre3 = await ops.op_db_explain("default", "EXPLAIN format=traditional SELECT 1", null, null);
      const pre4 = await ops.op_db_explain("default", "EXPLAIN (ANALYZE false) SELECT 1", null, null);
      const errSql = await ops.op_db_explain("default", "SELECT 1", null, {timeoutMs: -5}).then(() => "OK", e => String(e.message ?? e));
      return json.ok({ ok, pre: pre.plan.operation, pre2: pre2.plan.operation, pre3: pre3.plan.operation, pre4: pre4.plan.operation, errSql });
    })();"#).await;
    assert_eq!(out["code"], 0, "{out}");
    assert!(
        out["data"]["ok"]["plan"]["operation"]
            .as_str()
            .unwrap()
            .contains("Seq Scan"),
        "{out}"
    );

    // PG 空行 -> 空树
    let out_pg_empty = run_with(vec![], "postgres", r#"(async () => json.ok(await Deno.core.ops.op_db_explain("default", "SELECT 1", null, null)))();"#).await;
    assert_eq!(out_pg_empty["code"], 0, "{out_pg_empty}");
    assert_eq!(out_pg_empty["data"]["plan"]["operation"], "unknown");

    // MySQL：合法 JSON 字符串 + 非字符串 cell + 空行错误 + 坏 JSON 错误
    let my_plan =
        json!({"query_block": {"table": {"table_name": "t", "access_type": "ALL"}}}).to_string();
    let out_my = run_with(
        vec![json!({"EXPLAIN": my_plan})],
        "mysql",
        r#"(async () => {
      try {
        const ok = await Deno.core.ops.op_db_explain("default", "SELECT * FROM t", null, null);
        return json.ok({ op: ok.plan.children[0].operation ?? ok.plan.operation });
      } catch (e) { return json.ok({ err: String(e.message ?? e) }); }
    })();"#,
    )
    .await;
    assert_eq!(out_my["code"], 0, "{out_my}");

    // MySQL 空结果 -> explain: empty result
    let out_my_empty = run_with(vec![], "mysql", r#"(async () => {
      try { await Deno.core.ops.op_db_explain("default", "SELECT 1", null, null); return json.ok("NO"); }
      catch (e) { return json.ok(String(e.message ?? e)); }
    })();"#).await;
    assert!(
        out_my_empty["data"]
            .as_str()
            .unwrap()
            .contains("empty result"),
        "{out_my_empty}"
    );

    // MySQL 坏 JSON 字符串 -> bad plan json；非字符串 cell（数字）走 other => clone 分支
    let out_my_bad = run_with(vec![json!({"EXPLAIN": "{bad"})], "mysql", r#"(async () => {
      try { await Deno.core.ops.op_db_explain("default", "SELECT 1", null, null); return json.ok("NO"); }
      catch (e) { return json.ok(String(e.message ?? e)); }
    })();"#).await;
    assert!(
        out_my_bad["data"]
            .as_str()
            .unwrap()
            .contains("bad plan json"),
        "{out_my_bad}"
    );
    let out_my_nonjson = run_with(vec![json!({"EXPLAIN": {"query_block": {"table": {"table_name": "x"}}}})], "mysql", r#"(async () => json.ok(await Deno.core.ops.op_db_explain("default", "SELECT 1", null, null)))();"#).await;
    assert_eq!(out_my_nonjson["code"], 0, "{out_my_nonjson}");

    // sqlite / jdbc 不支持 explain
    for d in ["sqlite", "jdbc"] {
        let o = run_with(vec![], d, r#"(async () => {
          try { await Deno.core.ops.op_db_explain("default", "SELECT 1", null, null); return json.ok("NO"); }
          catch (e) { return json.ok(String(e.message ?? e)); }
        })();"#).await;
        assert_ne!(o["data"], "NO", "{d}: {o}");
    }

    // op_db_ddl_diff：pg 正常返回 + unsupported partition 结构化错误 + bad spec 错误 + sqlite 拒绝
    let spec_ok = json!({"objectType": "table", "name": "t", "from": null, "to": {"columns": [{"name": "id", "nativeType": "int4"}]}});
    let spec_part = json!({"objectType": "table", "name": "t", "from": {"partitionBy": "a"}, "to": {"partitionBy": "b", "columns": [{"name": "id", "nativeType": "int4"}]}});
    let ddl_src = r#"(async () => {
      const ops = Deno.core.ops;
      const ok = await ops.op_db_ddl_diff("default", SPEC_OK);
      const partErr = await ops.op_db_ddl_diff("default", SPEC_PART).then(() => "NO", e => String(e.message ?? e));
      const badErr = await ops.op_db_ddl_diff("default", {objectType:"nope", name:"t"}).then(() => "NO", e => String(e.message ?? e));
      return json.ok({ n: ok.statements.length, partErr, badErr });
    })();"#.replace("SPEC_PART", &spec_part.to_string()).replace("SPEC_OK", &spec_ok.to_string());
    let out_ddl = run_with(vec![], "postgres", &ddl_src).await;
    assert_eq!(out_ddl["code"], 0, "{out_ddl}");
    assert_eq!(out_ddl["data"]["n"], 1);
    assert_ne!(out_ddl["data"]["partErr"], "NO");
    assert_ne!(out_ddl["data"]["badErr"], "NO");

    let out_sqlite_ddl = run_with(vec![], "sqlite", r#"(async () => {
      try { await Deno.core.ops.op_db_ddl_diff("default", {objectType:"table", name:"t", from:null, to:{}}); return json.ok("NO"); }
      catch (e) { return json.ok(String(e.message ?? e)); }
    })();"#).await;
    assert_ne!(out_sqlite_ddl["data"], "NO");
}

#[tokio::test(flavor = "current_thread")]
async fn db_introspect_list_ops_with_scripted_rows_and_errors() {
    let rows = vec![
        json!({"table_name": "t1", "table_schema": "public", "column_name": "id", "data_type": "integer", "ordinal_position": 1, "is_nullable": "NO", "index_name": "ix1", "constraint_name": "fk1"}),
        json!({"table_name": "t2", "table_schema": "public"}),
    ];
    let out = run_with(rows, "postgres", r#"(async () => {
      const ops = Deno.core.ops;
      const r = {};
      const t = async (k, p) => { try { const v = await p; r[k] = v; } catch (e) { r[k] = "E:" + String(e.message ?? e); } };
      await t("listTables", ops.op_db_list_tables("default", "t", null));
      await t("listTablesAll", ops.op_db_list_tables("default", null, null));
      await t("listSchemas", ops.op_db_list_schemas("default", null));
      await t("listDatabases", ops.op_db_list_databases("default", null));
      await t("listColumns", ops.op_db_list_columns("default", "t1", null));
      await t("listIndexes", ops.op_db_list_indexes("default", "t1", null));
      await t("listForeignKeys", ops.op_db_list_foreign_keys("default", "t1", null));
      await t("listTablesBadPrefix", ops.op_db_list_tables("default", "bad%prefix", null));
      await t("catalogKinds", (async () => {
        const kinds = {};
        for (const k of ["tables", "columns", "indexes", "foreignKeys", "schemas", "databases", "bad"]) {
          try { kinds[k] = await ops.op_db_catalog("default", k, "t1", null); } catch (e) { kinds[k] = "E"; }
        }
        return kinds;
      })());
      return json.ok(r);
    })();"#).await;
    assert_eq!(out["code"], 0, "{out}");
    assert!(
        out["data"]["listTables"].is_object() || out["data"]["listTables"].is_array(),
        "{out}"
    );
}
