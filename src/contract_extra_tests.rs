use super::*;
use serde_json::json;

#[test]
fn contract_registry_insert_and_check_request_paths() {
    let mut reg = InputContractRegistry::new();
    assert!(reg.is_empty());
    let c = InputContract::try_new(
        None,
        Some(json!({"type": "object", "properties": {"age": {"type": "integer"}}, "required": ["age"]})),
        Some(json!({"type": "object", "properties": {"tag": {"type": "string", "pattern": "^a"}}})),
        &mut Vec::new(),
    )
    .unwrap();
    let p = std::path::PathBuf::from("/tmp/api.ts");
    reg.insert(p.clone(), "get", c).unwrap();
    assert!(!reg.is_empty());
    assert_eq!(reg.len(), 1);
    assert!(reg.get(&p, "get").is_some());
    assert!(reg.get(&p, "post").is_none());

    // 未登记路由直接 Ok（138）
    let req = crate::bridge::RequestInfo {
        body: b"{bad".to_vec(),
        ..Default::default()
    };
    assert!(reg.check_request(&p, "post", &req).is_ok());
    // 已登记 body 契约 + 非空坏 JSON -> Err（143）
    let req2 = crate::bridge::RequestInfo {
        body: b"{bad".to_vec(),
        ..Default::default()
    };
    let err = reg.check_request(&p, "get", &req2).unwrap_err();
    assert!(err.contains("invalid JSON"), "{err}");

    // 空 query 使 required age 失败 / 合法 query + 合法 body 通过
    assert!(
        reg.check(&p, "get", &HashMap::new(), &HashMap::new(), None)
            .is_err()
    );
    let mut q = HashMap::new();
    q.insert("age".to_string(), "30".to_string());
    assert!(
        reg.check(&p, "get", &HashMap::new(), &q, Some(&json!({"tag": "abc"})))
            .is_ok()
    );
    assert!(
        reg.check(&p, "get", &HashMap::new(), &q, Some(&json!({"tag": "xbc"})))
            .is_err()
    );
}

#[test]
fn contract_audit_and_type_errors_cover_private_branches() {
    let mut pats = Vec::new();
    // audit_keywords 非对象 / pattern 非字符串 / required 非字符串项 / 数值关键字非数 / items 递归
    assert!(audit_keywords(&json!(5), "p", &mut pats).is_err());
    assert!(audit_keywords(&json!({"pattern": 5}), "p", &mut pats).is_err());
    assert!(audit_keywords(&json!({"pattern": "("}), "p", &mut pats).is_err());
    assert!(audit_keywords(&json!({"required": [1]}), "p", &mut pats).is_err());
    assert!(audit_keywords(&json!({"minimum": "x"}), "p", &mut pats).is_err());
    assert!(audit_keywords(&json!({"maximum": true}), "p", &mut pats).is_err());
    assert!(audit_keywords(&json!({"items": {"unknownKw": 1}}), "p", &mut pats).is_err());
    assert!(audit_keywords(&json!({"items": {"type": "string"}}), "p", &mut pats).is_ok());

    // audit_scalar_channel：非对象、properties 非对象、prop type 非法、嵌套 properties 拒绝
    let mut pp = Vec::new();
    assert!(audit_scalar_channel(&Some(json!(3)), "params", &mut pp).is_err());
    assert!(audit_scalar_channel(&Some(json!({"properties": []})), "params", &mut pp).is_err());
    assert!(
        audit_scalar_channel(
            &Some(json!({"properties": {"a": {"type": 7}}})),
            "params",
            &mut pp
        )
        .is_err()
    );
    assert!(
        audit_scalar_channel(
            &Some(json!({"properties": {"a": {"properties": {}}}})),
            "params",
            &mut pp
        )
        .is_err()
    );
    assert!(
        audit_scalar_channel(
            &Some(json!({"properties": {"a": {"type": "object"}}})),
            "params",
            &mut pp
        )
        .is_err()
    );
    assert!(audit_scalar_channel(&None, "params", &mut pp).is_ok());

    // audit_schema query 通道 + response 审计
    assert!(audit_schema(&json!({"query": {"properties": {"x": {"type": 5}}}})).is_err());
    assert!(
        audit_schema(
            &json!({"response": {"type": "object", "properties": {"a": {"type": "string"}}}})
        )
        .is_ok()
    );
    assert!(audit_schema(&json!({"response": 7})).is_err());

    // declared_types 全部形态
    assert_eq!(
        declared_types(&json!("string")).unwrap(),
        vec!["string".to_string()]
    );
    assert_eq!(declared_types(&json!(["string", "null"])).unwrap().len(), 2);
    assert!(declared_types(&json!([])).is_err());
    assert!(declared_types(&json!([5])).is_err());
    assert!(declared_types(&json!(5)).is_err());

    // coerce_one 各标量类型与强转失败
    assert_eq!(
        coerce_one("false", &["boolean".into()]),
        Some(Value::Bool(false))
    );
    assert_eq!(coerce_one("null", &["null".into()]), Some(Value::Null));
    assert_eq!(coerce_one("abc", &["null".into()]), None);
    assert_eq!(coerce_one("12", &["integer".into()]), Some(json!(12)));
    assert_eq!(coerce_one("bad", &["integer".into()]), None);
    assert_eq!(coerce_one("hi", &["string".into()]), Some(json!("hi")));

    // coerce_scalars：default 类型、nullable null 兜底、强转失败 Err
    let s = json!({"properties": {"n": {"type": ["integer", "null"]}, "m": {"type": "boolean"}}});
    let mut src = HashMap::new();
    src.insert("n".to_string(), "oops".to_string());
    src.insert("m".to_string(), "false".to_string());
    let v = coerce_scalars(&s, &src, "query").unwrap();
    assert!(v["n"].is_null() && v["m"] == json!(false));
    let s2 = json!({"properties": {"m": {"type": "boolean"}}});
    src.insert("m".to_string(), "not-bool".to_string());
    assert!(coerce_scalars(&s2, &src, "query").is_err());

    // check_value 各类型与约束失败臂
    let pats: HashMap<String, regex::Regex> = HashMap::new();
    assert!(check_value(&json!(5), &json!(1), "p", &pats).is_ok());
    assert!(!matches_type(&json!(null), "weird"));
    assert!(matches_type(&json!(null), "null"));
    assert!(matches_type(&json!(true), "boolean"));
    assert!(matches_type(&json!("s"), "string"));
    assert!(matches_type(&json!(1), "number"));
    assert!(matches_type(&json!(1), "integer"));
    assert!(matches_type(&json!({}), "object"));
    assert!(matches_type(&json!([]), "array"));

    assert!(check_value(&json!({"type": 5}), &json!(1), "p", &pats).is_err());
    assert!(check_value(&json!({"type": "number"}), &json!("s"), "p", &pats).is_err());
    assert!(check_value(&json!({"type": "string"}), &json!("s"), "p", &pats).is_ok());
    assert!(
        check_value(
            &json!({"type": "string", "nullable": true}),
            &json!(null),
            "p",
            &pats
        )
        .is_ok()
    );
    // enum 非数组 -> Ok
    assert!(check_value(&json!({"enum": "not-arr"}), &json!(1), "p", &pats).is_ok());
    assert!(check_value(&json!({"enum": ["a"]}), &json!("b"), "p", &pats).is_err());
    assert!(check_value(&json!({"enum": [1]}), &json!(1.0), "p", &pats).is_ok());
    // required 非字符串跳过 + properties 外额外键
    let obj_s = json!({"type": "object", "properties": {"a": {"type": "number"}}, "required": [1, "a"], "additionalProperties": false});
    assert!(check_value(&obj_s, &json!({"a": 1, "b": 2}), "p", &pats).is_err());
    assert!(check_value(&obj_s, &json!({}), "p", &pats).is_err());
    assert!(check_value(&obj_s, &json!({"a": 1}), "p", &pats).is_ok());
    let no_props = json!({"type": "object", "additionalProperties": false});
    assert!(check_value(&no_props, &json!({"x": 1}), "p", &pats).is_err());
    assert!(check_value(&no_props, &json!({}), "p", &pats).is_ok());
    // array items / minItems / maxItems
    let arr_s =
        json!({"type": "array", "items": {"type": "integer"}, "minItems": 2, "maxItems": 3});
    assert!(check_value(&arr_s, &json!([1, "x"]), "p", &pats).is_err());
    assert!(check_value(&arr_s, &json!([1]), "p", &pats).is_err());
    assert!(check_value(&arr_s, &json!([1, 2, 3, 4]), "p", &pats).is_err());
    assert!(check_value(&arr_s, &json!([1, 2]), "p", &pats).is_ok());
    // string minLength / maxLength / pattern 未预编译
    assert!(
        check_value(
            &json!({"type": "string", "minLength": 3}),
            &json!("ab"),
            "p",
            &pats
        )
        .is_err()
    );
    assert!(
        check_value(
            &json!({"type": "string", "maxLength": 2}),
            &json!("abcd"),
            "p",
            &pats
        )
        .is_err()
    );
    assert!(
        check_value(
            &json!({"type": "string", "pattern": "^a"}),
            &json!("abc"),
            "p",
            &pats
        )
        .is_err()
    );
    let mut pats2 = HashMap::new();
    pats2.insert("^a".to_string(), regex::Regex::new("^a").unwrap());
    assert!(
        check_value(
            &json!({"type": "string", "pattern": "^a"}),
            &json!("abc"),
            "p",
            &pats2
        )
        .is_ok()
    );

    // kind_of 六形态与数值相等比较
    assert_eq!(kind_of(&Value::Null), "null");
    assert_eq!(kind_of(&json!(true)), "boolean");
    assert_eq!(kind_of(&json!(1)), "number");
    assert_eq!(kind_of(&json!("a")), "string");
    assert_eq!(kind_of(&json!([])), "array");
    assert_eq!(kind_of(&json!({})), "object");
    assert!(values_eq(&json!(1), &json!(1.0)));
    assert!(!values_eq(&json!(1), &json!(1.5)));
    assert!(values_eq(&json!(u64::MAX), &json!(u64::MAX)));
}
