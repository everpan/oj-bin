use super::*;

#[test]
fn ldap_config_from_value_validation_matrix() {
    assert!(LdapConfig::from_value(&serde_json::json!([])).is_err());
    for bad in [
        serde_json::json!({"default": 1}),
        serde_json::json!({"default": {"url":"ldap://h","bogus":1}}),
        serde_json::json!({"default": {"url":"http://h"}}),
        serde_json::json!({"default": {"url":"ldap://h","timeout_ms":"100"}}),
        serde_json::json!({"default": {"url":"ldap://h","timeout_ms":10}}),
        serde_json::json!({"default": {"url":"ldap://h","timeout_ms":99999999}}),
        serde_json::json!({"default": {"url":"ldap://h","start_tls":"yes"}}),
        serde_json::json!({"default": {"url":"ldap://h","tls_skip_verify":1}}),
    ] {
        assert!(LdapConfig::from_value(&bad).is_err(), "{bad}");
    }
    let cfg = LdapConfig::from_value(&serde_json::json!({
        "default": {"url":"ldaps://h:636","bind_dn":"cn=admin","bind_pw":"pw","timeout_ms":5000,"start_tls":true,"tls_skip_verify":false},
        "alt": {"url":"ldap://h2"}
    })).unwrap();
    assert!(cfg.has("default") && cfg.has("alt") && !cfg.has("missing"));
    assert_eq!(
        cfg.instance_keys(),
        vec!["alt".to_string(), "default".to_string()]
    );
}

#[test]
fn validate_call_covers_all_ops_and_error_arms() {
    let cfg = LdapConfig::from_value(&serde_json::json!({"default":{"url":"ldap://h"}})).unwrap();

    assert!(validate_call(&serde_json::json!(1), &cfg).is_err());
    assert!(validate_call(&serde_json::json!({}), &cfg).is_err());
    assert!(validate_call(&serde_json::json!({"op":"whoami","key":1}), &cfg).is_err());
    assert!(validate_call(&serde_json::json!({"op":"whoami","key":"missing"}), &cfg).is_err());

    // whoami（key 缺省 / null）
    let w = validate_call(&serde_json::json!({"op":"whoami"}), &cfg).unwrap();
    assert_eq!(w, serde_json::json!({"op":"whoami","key":"default"}));
    assert!(validate_call(&serde_json::json!({"op":"whoami","key":null}), &cfg).is_ok());
    assert!(validate_call(&serde_json::json!({"op":"unknown"}), &cfg).is_err());

    // bind
    assert!(validate_call(&serde_json::json!({"op":"bind","dn":"cn=a"}), &cfg).is_err());
    assert!(validate_call(&serde_json::json!({"op":"bind","dn":1,"pw":"p"}), &cfg).is_err());
    assert!(validate_call(&serde_json::json!({"op":"bind","dn":"cn=a","pw":1}), &cfg).is_err());
    let b = validate_call(&serde_json::json!({"op":"bind","dn":"cn=a","pw":"p"}), &cfg).unwrap();
    assert_eq!(b["dn"], "cn=a");

    // search / search_paged 参数分支
    assert!(validate_call(&serde_json::json!({"op":"search"}), &cfg).is_err());
    for bad in [
        serde_json::json!({"op":"search","base":"dc=x","scope":"bad"}),
        serde_json::json!({"op":"search","base":"dc=x","scope":1}),
        serde_json::json!({"op":"search","base":"dc=x","filter":1}),
        serde_json::json!({"op":"search","base":"dc=x","attrs":"cn"}),
        serde_json::json!({"op":"search","base":"dc=x","attrs":[1]}),
        serde_json::json!({"op":"search","base":"dc=x","bindDn":1}),
        serde_json::json!({"op":"search","base":"dc=x","bindPw":1}),
    ] {
        assert!(validate_call(&bad, &cfg).is_err(), "{bad}");
    }
    let s = validate_call(&serde_json::json!({"op":"search","base":"dc=x"}), &cfg).unwrap();
    assert_eq!(s["scope"], "sub");
    assert_eq!(s["filter"], "(objectClass=*)");
    assert!(s.get("bind_dn").is_none() && s.get("page_size").is_none());

    let s2 = validate_call(
        &serde_json::json!({
            "op":"search","base":"dc=x","scope":"base","filter":"(cn=a)","attrs":["cn"],
            "bindDn":"cn=u","bindPw":"pw"
        }),
        &cfg,
    )
    .unwrap();
    assert_eq!(s2["scope"], "base");
    assert_eq!(s2["bind_dn"], "cn=u");
    assert_eq!(s2["bind_pw"], "pw");

    let sp_def = validate_call(
        &serde_json::json!({"op":"search_paged","base":"dc=x"}),
        &cfg,
    )
    .unwrap();
    assert_eq!(sp_def["page_size"], 500);
    assert!(
        validate_call(
            &serde_json::json!({"op":"search_paged","base":"dc=x","scope":"one"}),
            &cfg
        )
        .is_ok()
    );
    assert!(
        validate_call(
            &serde_json::json!({"op":"search_paged","base":"dc=x","page_size":10000}),
            &cfg
        )
        .is_ok()
    );
    for ps in [
        serde_json::json!(0),
        serde_json::json!(10001),
        serde_json::json!(-1),
        serde_json::json!("500"),
    ] {
        assert!(
            validate_call(
                &serde_json::json!({"op":"search_paged","base":"dc=x","page_size":ps}),
                &cfg
            )
            .is_err()
        );
    }

    // compare
    for bad in [
        serde_json::json!({"op":"compare","attr":"a","val":"v"}),
        serde_json::json!({"op":"compare","dn":"d","val":"v"}),
        serde_json::json!({"op":"compare","dn":"d","attr":"a"}),
        serde_json::json!({"op":"compare","dn":"d","attr":"a","val":1}),
    ] {
        assert!(validate_call(&bad, &cfg).is_err());
    }
    let c = validate_call(
        &serde_json::json!({"op":"compare","dn":"d","attr":"a","val":"v"}),
        &cfg,
    )
    .unwrap();
    assert_eq!(c["val"], "v");
}
