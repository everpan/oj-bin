use super::*;
use serde_json::json;

#[test]
fn dialect_info_summary_serialize_and_caps_parse_error_arms() {
    let caps = DialectCaps {
        placeholder: PlaceholderStyle::Colon,
        id: IdStrategy::None,
        stream: true,
        cancel: true,
    };
    let info = DialectInfo::new("oracle", caps);
    assert_eq!(info.summary(), "placeholder=: id=none stream cancel");
    let s = serde_json::to_string(&info).unwrap();
    assert!(s.contains("placeholder_colon"), "{s}");

    let caps2 = DialectCaps {
        placeholder: PlaceholderStyle::Dollar,
        id: IdStrategy::TwoStep,
        stream: false,
        cancel: false,
    };
    assert_eq!(
        DialectInfo::new("x", caps2).summary(),
        "placeholder=$ id=two_step"
    );
    let caps3 = DialectCaps {
        placeholder: PlaceholderStyle::Q,
        id: IdStrategy::Returning,
        stream: false,
        cancel: true,
    };
    assert_eq!(
        DialectInfo::new("x", caps3).summary(),
        "placeholder=? id=returning cancel"
    );

    // CapsError Display 全形态
    assert_eq!(
        CapsError::Unknown("u".into()).to_string(),
        "unknown capability \"u\""
    );
    assert_eq!(
        CapsError::BadJson("b".into()).to_string(),
        "describe json invalid: b"
    );
    assert_eq!(
        CapsError::MissingGroup("g").to_string(),
        "missing capability group \"g\""
    );
    assert_eq!(
        CapsError::DuplicateGroup("g").to_string(),
        "duplicate capability in group \"g\""
    );

    // caps_from_json 错误与边界分支
    assert!(matches!(caps_from_json("[]"), Err(CapsError::BadJson(_))));
    assert!(matches!(
        caps_from_json(r#"{"dialect":"   "}"#),
        Err(CapsError::MissingGroup(_))
    ));
    assert!(matches!(
        caps_from_json(r#"{"dialect":"x","capabilities":5}"#),
        Err(CapsError::BadJson(_))
    ));
    // 空串 vendorDialect -> None
    let base = json!({"dialect": "pgx", "vendorDialect": "   ", "capabilities": ["placeholder_q", "id_returning"]});
    let di = caps_from_json(&base.to_string()).unwrap();
    assert_eq!(di.vendor_dialect, None);
    assert_eq!(di.summary(), "placeholder=? id=returning");
    // vendorDialect 非字符串类型错误
    let mut bad_vd = base.clone();
    bad_vd["vendorDialect"] = json!(5);
    assert!(caps_from_json(&bad_vd.to_string()).is_err());
    // capabilities 非字符串元素 + 未知能力串（含 vendor_ 前缀分支）
    for cap in [
        json!(5),
        json!("vendor_custom_thing"),
        json!("totally_unknown"),
    ] {
        let mut b = base.clone();
        b["capabilities"] = json!(["placeholder_q", "id_returning", cap]);
        let r = caps_from_json(&b.to_string());
        assert!(
            r.is_err(),
            "cap {cap} should fail or be recorded per contract: {r:?}"
        );
    }
    // 缺 id 组与重复 cancel
    let no_id = json!({"dialect": "x", "capabilities": ["placeholder_q"]});
    assert!(matches!(
        caps_from_json(&no_id.to_string()),
        Err(CapsError::MissingGroup(_))
    ));
    let dup_cancel =
        json!({"dialect": "x", "capabilities": ["placeholder_q", "id_none", "cancel", "cancel"]});
    assert!(matches!(
        caps_from_json(&dup_cancel.to_string()),
        Err(CapsError::DuplicateGroup(_))
    ));
}
