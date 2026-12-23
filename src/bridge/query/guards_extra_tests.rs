use super::*;
use crate::bridge::SqlGuard;
use crate::bridge::registry::ColumnType;

fn treg() -> SchemaRegistry {
    SchemaRegistry::new()
        .table("tt", &["id"], &["id", "tenant_id", "name"])
        .table("plain", &["id"], &["id", "name"])
}

fn parse(v: &Value) -> QueryReq {
    serde_json::from_value(v.clone()).unwrap()
}

#[test]
fn apply_tenant_covers_deny_warn_insert_update_from_select_and_system() {
    let reg = treg();

    // system 逃生口
    let mut r0 = parse(&serde_json::json!({"table":"tt","verb":"select"}));
    assert!(apply_tenant(&mut r0, &reg, None, SqlGuard::Deny, true).is_ok());
    assert!(r0.conditions.is_empty());

    // tid=None Deny / Warn
    let mut r_deny = parse(&serde_json::json!({"table":"tt","verb":"select"}));
    assert!(apply_tenant(&mut r_deny, &reg, None, SqlGuard::Deny, false).is_err());
    let mut r_warn = parse(
        &serde_json::json!({"table":"tt","verb":"select","joins":[{"table":"tt","on":[{"left":"a","right":"b"}]}]}),
    );
    assert!(apply_tenant(&mut r_warn, &reg, None, SqlGuard::Warn, false).is_ok());
    assert!(r_warn.conditions.is_empty());

    // select with alias + join: 注入 tt.tenant_id 与 join.tenant_id
    let mut r_sel = parse(&serde_json::json!({
        "table":"tt as u","verb":"select","joins":[{"table":"tt as j","on":[{"left":"a","right":"b"}]},{"table":"plain","on":[{"left":"a","right":"b"}]}]
    }));
    // "tt as u" 不是真名 reg.get 为 None -> touched 仅来自 scoped 真名；改用真名基表 + join 别名测 scoped join 分支
    assert!(apply_tenant(&mut r_sel, &reg, Some("t1"), SqlGuard::Deny, false).is_ok());

    let mut r_sel2 = parse(&serde_json::json!({
        "table":"plain","verb":"select","joins":[{"table":"tt","as":"x","on":[{"left":"a","right":"b"}]}]
    }));
    assert!(apply_tenant(&mut r_sel2, &reg, Some("t1"), SqlGuard::Deny, false).is_ok());
    assert!(!r_sel2.conditions.is_empty());

    // insert values: 匹配 / 不匹配 / 缺失自动补
    let mut ins_ok = parse(
        &serde_json::json!({"table":"tt","verb":"insert","values":[{"tenant_id":"t1","name":"a"},{"name":"b"}]}),
    );
    assert!(apply_tenant(&mut ins_ok, &reg, Some("t1"), SqlGuard::Deny, false).is_ok());
    assert_eq!(ins_ok.values[1]["tenant_id"], serde_json::json!("t1"));
    let mut ins_bad =
        parse(&serde_json::json!({"table":"tt","verb":"insert","values":[{"tenant_id":"other"}]}));
    assert!(apply_tenant(&mut ins_bad, &reg, Some("t1"), SqlGuard::Deny, false).is_err());
    // insert tid=None Deny -> Err
    let mut ins_none =
        parse(&serde_json::json!({"table":"tt","verb":"insert","values":[{"name":"a"}]}));
    assert!(apply_tenant(&mut ins_none, &reg, None, SqlGuard::Deny, false).is_err());

    // insert from_select 注入常量列 + insert_cols 已含 tenant_id 拒绝
    let mut ifs = parse(&serde_json::json!({
        "table":"tt","verb":"insert","insert_cols":["name"],
        "from_select":{"table":"plain","columns":["name"]}
    }));
    assert!(apply_tenant(&mut ifs, &reg, Some("t1"), SqlGuard::Deny, false).is_ok());
    assert!(ifs.insert_cols.contains(&"tenant_id".to_string()));
    assert_eq!(ifs.from_select.as_ref().unwrap().columns.len(), 2);
    let mut ifs_bad = parse(&serde_json::json!({
        "table":"tt","verb":"insert","insert_cols":["tenant_id","name"],
        "from_select":{"table":"plain","columns":["tenant_id","name"]}
    }));
    assert!(apply_tenant(&mut ifs_bad, &reg, Some("t1"), SqlGuard::Deny, false).is_err());

    // from_select 源本身是租户表 -> 递归收窄
    let mut cross = parse(&serde_json::json!({
        "table":"plain","verb":"insert","insert_cols":["name"],
        "from_select":{"table":"tt","columns":["name"]}
    }));
    assert!(apply_tenant(&mut cross, &reg, Some("t1"), SqlGuard::Deny, false).is_ok());
    assert_eq!(cross.from_select.as_ref().unwrap().conditions.len(), 1);

    // update sets.tenant_id 匹配 / 逃逸 / tid=None
    let mut up_ok = parse(
        &serde_json::json!({"table":"tt","verb":"update","sets":{"tenant_id":"t1"},"conditions":[{"field":"id","op":"eq","value":1}]}),
    );
    assert!(apply_tenant(&mut up_ok, &reg, Some("t1"), SqlGuard::Deny, false).is_ok());
    let mut up_bad =
        parse(&serde_json::json!({"table":"tt","verb":"update","sets":{"tenant_id":"t2"}}));
    assert!(apply_tenant(&mut up_bad, &reg, Some("t1"), SqlGuard::Deny, false).is_err());
    let mut up_warn_none =
        parse(&serde_json::json!({"table":"tt","verb":"update","sets":{"tenant_id":"t2"}}));
    assert!(apply_tenant(&mut up_warn_none, &reg, None, SqlGuard::Warn, false).is_err());
}

#[test]
fn apply_tenant_recurses_cte_union_case_and_condition_trees() {
    let reg = treg();
    // CTE 名遮蔽真表：cte_name("tt") 为 true -> 基表 tt 不被 scoped
    let mut cte_shadow = parse(&serde_json::json!({
        "table":"tt","verb":"select",
        "with":[{"name":"tt","columns":["id"],"query":{"table":"tt","columns":["id"]}}]
    }));
    assert!(apply_tenant(&mut cte_shadow, &reg, Some("t1"), SqlGuard::Deny, false).is_ok());

    // 条件树 And/Or/Not/Leaf(subquery)/Exists + having + case when + unions
    let sub = serde_json::json!({"table":"tt","columns":["id"]});
    let mut deep = parse(&serde_json::json!({
        "table":"plain","verb":"select",
        "conditions":[
            {"and":[{"field":"id","op":"in","subquery":sub.clone()},{"not":{"exists":sub.clone()}}]},
            {"or":[{"field":"name","op":"eq","value":"x"}]}
        ],
        "having":{"field":"id","op":"gt","value":1},
        "columns":[{"case":{"when":[{"cond":{"exists":sub.clone()},"then":1}],"else":0},"as":"c"}],
        "unions":[{"kind":"all","query":{"table":"tt","verb":"select"}}]
    }));
    assert!(apply_tenant(&mut deep, &reg, Some("t1"), SqlGuard::Deny, false).is_ok());
    assert_eq!(deep.unions[0].query.conditions.len(), 1);
}

#[test]
fn tenant_value_numeric_and_bigint_u64_boundaries() {
    let reg = SchemaRegistry::new()
        .table_owned_shared_typed(
            "o",
            "int_t",
            &["id"],
            &[
                ("id", ColumnType::Integer),
                ("tenant_id", ColumnType::Integer),
            ],
            false,
        )
        .table_owned_shared_typed(
            "o",
            "big_t",
            &["id"],
            &[
                ("id", ColumnType::Integer),
                ("tenant_id", ColumnType::BigInt),
            ],
            false,
        );
    assert!(tenant_value(&reg, "int_t", "42").unwrap().is_number());
    assert!(
        tenant_value(&reg, "big_t", "18446744073709551615")
            .unwrap()
            .get("$oj$u64")
            .is_some()
    );
    assert!(tenant_value(&reg, "int_t", "abc").is_err());
}
