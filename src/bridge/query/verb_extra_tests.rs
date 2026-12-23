use super::super::cond::Qv;
use super::super::types::QueryReq;
use super::{build_statement, validate_verb, value_to_json};
use crate::bridge::SchemaRegistry;
use crate::bridge::db::Dialect;
use serde_json::{Value, json};

fn reg() -> SchemaRegistry {
    SchemaRegistry::new()
        .table("t", &["id"], &["id", "name", "age", "tag", "ok"])
        .table("u", &["id"], &["id", "name", "age"])
}

fn req(v: &Value) -> QueryReq {
    serde_json::from_value(v.clone())
        .unwrap_or_else(|e| panic!("QueryReq parse failed: {e} from {v}"))
}

fn merge(base: &Value, patch: &Value) -> Value {
    let mut m = base.as_object().unwrap().clone();
    for (k, v) in patch.as_object().unwrap() {
        if v.is_null() {
            m.remove(k);
        } else {
            m.insert(k.clone(), v.clone());
        }
    }
    Value::Object(m)
}

#[test]
fn verb_validate_reject_matrix_covers_all_arms() {
    let sel = json!({"table": "t"});
    for patch in [
        json!({"values": [{"name": "x"}]}),
        json!({"sets": {"name": "x"}}),
        json!({"returning": ["id"]}),
        json!({"or_ignore": true}),
        json!({"from_select": {"table": "u"}}),
        json!({"insert_cols": ["name"]}),
    ] {
        assert!(
            validate_verb(&req(&merge(&sel, &patch))).is_err(),
            "select patch {patch}"
        );
    }
    let ins = json!({"table": "t", "verb": "insert", "values": [{"name": "a"}]});
    let ins_patches = [
        json!({"from_select": {"table": "u"}}),
        json!({"values": null}),
        json!({"from_select": {"table": "u"}, "insert_cols": ["name"]}),
        json!({"insert_cols": ["name"]}),
        json!({"values": null, "from_select": {"table": "u", "columns": []}, "insert_cols": ["name"]}),
        json!({"values": null, "from_select": {"table": "u", "columns": ["*"]}, "insert_cols": ["name"]}),
        json!({"conditions": [{"field": "id", "op": "eq", "value": 1}]}),
        json!({"order_by": [{"field": "id"}]}),
        json!({"limit": 1}),
        json!({"offset": 2}),
        json!({"joins": [{"table": "u", "on": [{"left": "t.id", "right": "u.id"}]}]}),
        json!({"distinct": true}),
        json!({"group_by": ["name"]}),
        json!({"having": {"field": "id", "op": "eq", "value": 1}}),
        json!({"unions": [{"query": {"table": "u"}}]}),
        json!({"with": [{"name": "c", "columns": ["id"], "query": {"table": "t"}}]}),
        json!({"columns": ["id"]}),
    ];
    for p in ins_patches {
        let merged = merge(&ins, &p);
        if let Ok(r) = serde_json::from_value::<QueryReq>(merged.clone()) {
            assert!(
                validate_verb(&r).is_err(),
                "insert patch should reject: {p} -> {merged}"
            );
        }
    }

    let upd = json!({"table": "t", "verb": "update", "sets": {"name": "b"}, "conditions": [{"field": "id", "op": "eq", "value": 1}]});
    for p in [
        json!({"truncate": true}),
        json!({"joins": [{"table": "u", "on": [{"left": "t.id", "right": "u.id"}]}]}),
        json!({"columns": ["id"]}),
        json!({"returning": ["id"]}),
        json!({"distinct": true}),
        json!({"group_by": ["id"]}),
        json!({"having": {"field": "id", "op": "eq", "value": 1}}),
        json!({"unions": [{"query": {"table": "u"}}]}),
        json!({"with": [{"name": "c", "columns": ["id"], "query": {"table": "t"}}]}),
        json!({"sets": {}}),
        json!({"conditions": null}),
        json!({"limit": 1}),
        json!({"or_ignore": true}),
        json!({"from_select": {"table": "u"}}),
    ] {
        let merged = merge(&upd, &p);
        if let Ok(r) = serde_json::from_value::<QueryReq>(merged.clone()) {
            assert!(
                validate_verb(&r).is_err(),
                "update patch should reject: {p}"
            );
        }
    }
    let del_no_where: QueryReq =
        serde_json::from_value(json!({"table": "t", "verb": "delete"})).unwrap();
    assert!(validate_verb(&del_no_where).is_err());
    let del_truncate: QueryReq =
        serde_json::from_value(json!({"table": "t", "verb": "delete", "truncate": true})).unwrap();
    assert!(validate_verb(&del_truncate).is_ok());
    let aliased_dml: QueryReq =
        serde_json::from_value(json!({"table": "t as x", "verb": "delete", "truncate": true}))
            .unwrap();
    assert!(validate_verb(&aliased_dml).is_err());
}

#[test]
fn build_statement_positive_and_error_branches() {
    let r = reg();
    for d in [Dialect::Sqlite, Dialect::Postgres, Dialect::MySql] {
        // 复杂 select：聚合（带/不带别名）、case、window、group_by、order_by、join on 两种形态
        let s = req(&json!({
            "table": "t as x",
            "columns": [
                {"fn": "avg", "field": "age"},
                {"fn": "min", "field": "age", "as": "min_age"},
                {"fn": "max", "field": "age"},
                {"fn": "sum", "field": "age", "as": "sum_age"},
                {"fn": "count", "field": "id"},
                {"lit": "svc", "as": "scope"},
                {"case": {"when": [{"cond": {"field": "age", "op": "gt", "value": 18}, "then": "adult"}], "else": "minor"}, "as": "grp"},
                {"window": {"fn": "row_number", "partition_by": ["tag"], "order_by": [{"field": "age", "dir": "desc"}]}, "as": "rn"},
                {"window": {"fn": "rank", "order_by": [{"field": "id"}]}, "as": "rk"},
                {"window": {"fn": "dense_rank", "partition_by": ["tag"], "order_by": [{"field": "age", "dir": "asc"}]}, "as": "dr"}
            ],
            "joins": [
                {"table": "u", "on": [{"left": "x.id", "right": "u.id"}, {"left": "u.age", "op": "gt", "value": 1}]}
            ],
            "conditions": [{"or": [{"field": "ok", "op": "eq", "value": true}, {"not": {"field": "name", "op": "eq", "value": "x"}}]}],
            "group_by": ["tag", "x.name"],
            "order_by": [{"field": "age", "dir": "desc"}]
        }));
        let (sql, _p) = build_statement(&s, &r, d).expect("complex select builds");
        assert!(!sql.is_empty());

        // join on 空数组
        let bad_join = req(&json!({"table": "t", "joins": [{"table": "u", "on": []}]}));
        assert!(build_statement(&bad_join, &r, d).is_err());
        // join on 非法列
        let bad_col = req(
            &json!({"table": "t", "joins": [{"table": "u", "on": [{"left": "bogus", "right": "u.id"}]}]}),
        );
        assert!(build_statement(&bad_col, &r, d).is_err());

        // union：合法 + 空 columns 拒绝 + 列数不等拒绝
        let uni_ok = req(
            &json!({"table": "t", "columns": ["name"], "unions": [{"kind": "all", "query": {"table": "u", "columns": ["name"]}}, {"kind": "distinct", "query": {"table": "u", "columns": ["name"]}}]}),
        );
        assert!(build_statement(&uni_ok, &r, d).is_ok());
        let uni_empty =
            req(&json!({"table": "t", "columns": ["name"], "unions": [{"query": {"table": "u"}}]}));
        assert!(build_statement(&uni_empty, &r, d).is_err());
        let uni_cnt = req(
            &json!({"table": "t", "columns": ["name", "id"], "unions": [{"query": {"table": "u", "columns": ["name"]}}]}),
        );
        assert!(build_statement(&uni_cnt, &r, d).is_err());

        // with CTE
        let cte_ok = req(
            &json!({"table": "t", "columns": ["name"], "with": [{"name": "ct", "columns": ["a", "b"], "query": {"table": "u", "columns": ["id", "name"]}}]}),
        );
        let _ = build_statement(&cte_ok, &r, d);

        // insert fromSelect 正常 + 列数不齐 + 未知 insert 列
        let ins_sel = req(
            &json!({"table": "t", "verb": "insert", "from_select": {"table": "u", "columns": ["name"]}, "insert_cols": ["name"]}),
        );
        assert!(build_statement(&ins_sel, &r, d).is_ok());
        let ins_mis = req(
            &json!({"table": "t", "verb": "insert", "from_select": {"table": "u", "columns": ["name"]}, "insert_cols": ["name", "age"]}),
        );
        assert!(build_statement(&ins_mis, &r, d).is_err());
        let ins_badcol = req(
            &json!({"table": "t", "verb": "insert", "from_select": {"table": "u", "columns": ["name"]}, "insert_cols": ["nope"]}),
        );
        assert!(build_statement(&ins_badcol, &r, d).is_err());

        // insert values：orIgnore、键集不一致、未知键、returning
        let or_ign = req(
            &json!({"table": "t", "verb": "insert", "values": [{"name": "a"}], "or_ignore": true}),
        );
        assert!(build_statement(&or_ign, &r, d).is_ok());
        let or_ign_fs = req(
            &json!({"table": "t", "verb": "insert", "from_select": {"table": "u", "columns": ["name"]}, "insert_cols": ["name"], "or_ignore": true}),
        );
        assert!(build_statement(&or_ign_fs, &r, d).is_ok());
        let ret = req(
            &json!({"table": "t", "verb": "insert", "values": [{"name": "a"}], "returning": if d == Dialect::MySql { json!(["id"]) } else { json!(["id", "name"]) }}),
        );
        assert!(build_statement(&ret, &r, d).is_ok());
        if d == Dialect::MySql {
            let ret2 = req(
                &json!({"table": "t", "verb": "insert", "values": [{"name": "a"}], "returning": ["id", "name"]}),
            );
            assert!(build_statement(&ret2, &r, d).is_err());
        }
        let bad_ret = req(
            &json!({"table": "t", "verb": "insert", "values": [{"name": "a"}], "returning": ["bad"]}),
        );
        assert!(build_statement(&bad_ret, &r, d).is_err());
        let diff_keys = req(
            &json!({"table": "t", "verb": "insert", "values": [{"name": "a", "age": 1}, {"name": "b"}]}),
        );
        assert!(build_statement(&diff_keys, &r, d).is_err());
        let bad_ik = req(&json!({"table": "t", "verb": "insert", "values": [{"badcol": 1}]}));
        assert!(build_statement(&bad_ik, &r, d).is_err());

        // update / delete
        let upd_ok = req(
            &json!({"table": "t", "verb": "update", "sets": {"name": "z"}, "conditions": [{"field": "id", "op": "eq", "value": 1}]}),
        );
        assert!(build_statement(&upd_ok, &r, d).is_ok());
        let upd_badset = req(
            &json!({"table": "t", "verb": "update", "sets": {"bad": 1}, "conditions": [{"field": "id", "op": "eq", "value": 1}]}),
        );
        assert!(build_statement(&upd_badset, &r, d).is_err());
        let upd_notbl = req(
            &json!({"table": "missing", "verb": "update", "sets": {"name": 1}, "conditions": [{"field": "id", "op": "eq", "value": 1}]}),
        );
        assert!(build_statement(&upd_notbl, &r, d).is_err());
        let del_ok = req(
            &json!({"table": "t", "verb": "delete", "conditions": [{"field": "id", "op": "eq", "value": 1}]}),
        );
        assert!(build_statement(&del_ok, &r, d).is_ok());
        let del_notbl = req(&json!({"table": "missing", "verb": "delete", "truncate": true}));
        assert!(build_statement(&del_notbl, &r, d).is_err());
    }
}

#[test]
fn value_to_json_covers_all_qv_variants() {
    let vals = [
        (Qv::Bool(Some(true)), json!(true)),
        (Qv::TinyInt(Some(1)), json!(1)),
        (Qv::SmallInt(Some(2)), json!(2)),
        (Qv::Int(Some(3)), json!(3)),
        (Qv::BigInt(Some(4)), json!(4)),
        (Qv::TinyUnsigned(Some(5)), json!(5)),
        (Qv::SmallUnsigned(Some(6)), json!(6)),
        (Qv::Unsigned(Some(7)), json!(7)),
        (
            Qv::BigUnsigned(Some(u64::MAX)),
            json!({"$oj$u64": u64::MAX.to_string()}),
        ),
        (Qv::String(Some("s".into())), json!("s")),
        (Qv::Bool(None), Value::Null),
    ];
    for (qv, expect) in vals {
        assert_eq!(value_to_json(&qv).unwrap(), expect);
    }
    assert_eq!(value_to_json(&Qv::Float(Some(1.5f32))).unwrap(), json!(1.5));
    assert_eq!(value_to_json(&Qv::Double(Some(2.5))).unwrap(), json!(2.5));
    assert_eq!(
        value_to_json(&Qv::Float(Some(f32::NAN))).unwrap(),
        Value::Null
    );
}
