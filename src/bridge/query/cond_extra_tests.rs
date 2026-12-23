use sea_query::Expr;
use serde_json::json;

use super::*;

fn mk_cond(op: Op, value: Option<serde_json::Value>, escape: Option<&str>) -> Cond {
    Cond {
        field: "f".into(),
        op,
        value,
        escape: escape.map(str::to_string),
        subquery: None,
    }
}

#[test]
fn cond_op_names_classes_and_apply_all_ops() {
    let ops = [
        (Op::Eq, "eq"),
        (Op::Ne, "ne"),
        (Op::Gt, "gt"),
        (Op::Gte, "gte"),
        (Op::Lt, "lt"),
        (Op::Lte, "lte"),
        (Op::In, "in"),
        (Op::Like, "like"),
        (Op::IsNull, "isnull"),
        (Op::Contains, "contains"),
        (Op::StartsWith, "startswith"),
        (Op::EndsWith, "endswith"),
    ];
    for (op, name) in ops {
        assert_eq!(op.name(), name);
        let _ = op.class();
        for v in [
            json!(7),
            json!(null),
            json!(["a", 2]),
            json!([]),
            json!("abc"),
            json!({"k": 1}),
        ] {
            let r = op.apply(Expr::col("c"), &v);
            if op == Op::In && (v == json!([]) || !v.is_array()) {
                assert!(r.is_err(), "{op:?} {v} should reject");
            }
        }
        // apply 缺值 / 非数组分支
        if op == Op::In {
            assert!(op.apply(Expr::col("c"), &json!(null)).is_err());
        }
    }

    // to_qv：i64/u64 标记、字符串/非字符串/空串
    assert!(matches!(
        to_qv(&json!({"$oj$u64": "99"})),
        Qv::BigUnsigned(Some(99))
    ));
    let _ = to_qv(&json!(null));
    let _ = to_qv(&json!(""));
    let _ = to_qv(&json!(true));
    assert_eq!(text_of(&json!("s")), "s");
    assert_eq!(text_of(&json!(123)), "123");
    assert_eq!(escape_like("a%b_c#d", '#'), "a#%b#_c##d");
}

#[test]
fn cond_apply_op_all_branches_and_escape_validation() {
    let vals = [
        None,
        Some(json!(null)),
        Some(json!(42)),
        Some(json!(["a", "b"])),
        Some(json!([])),
        Some(json!(1.5)),
    ];
    for op in [
        Op::Eq,
        Op::Ne,
        Op::Gt,
        Op::Gte,
        Op::Lt,
        Op::Lte,
        Op::In,
        Op::Like,
        Op::IsNull,
        Op::Contains,
        Op::StartsWith,
        Op::EndsWith,
    ] {
        for v in &vals {
            for esc in [None, Some("#"), Some("ab"), Some("")] {
                let c = mk_cond(op, v.clone(), esc);
                let r = apply_op(Expr::col("c"), &c);
                if esc == Some("ab") || esc == Some("") {
                    assert!(r.is_err(), "bad escape must fail before op dispatch");
                }
            }
        }
    }
}
