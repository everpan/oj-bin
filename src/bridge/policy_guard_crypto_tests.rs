use std::sync::Arc;

use serde_json::{Value, json};

use super::crypto::JwtCfg;
use super::runtime::{KillSwitch, RuntimePool, run_to_completion};
use super::{Bridge, Extras, InMemoryKV, ReqState, SchemaRegistry};
use super::{db_policy, guard};

#[test]
fn db_policy_risk_classify_redact_and_operator_branches() {
    use db_policy::{Reason, Risk};
    assert_eq!(Risk::Ddl.as_str(), "ddl");
    assert_eq!(Risk::Transaction.as_str(), "tx");
    assert_eq!(Risk::Write.as_str(), "write");
    assert_eq!(Reason::DdlDenied.as_str(), "db_ddl_denied");
    assert_eq!(Reason::DangerousWrite.as_str(), "db_dangerous_write");

    let sqls = [
        "",
        "   ",
        "UPDATE t SET a = 1",
        "UPDATE t SET a = 1 WHERE id = 2",
        "UPDATE t SET a = 1 WHERE 1 = 1",
        "DELETE FROM t WHERE a = a",
        "DELETE FROM t WHERE a IS NULL OR b IS NOT NULL",
        "DELETE FROM t WHERE a = 1 ORDER BY id LIMIT 10",
        "DELETE FROM t WHERE a = 1 RETURNING id",
        "DROP TABLE t",
        "CREATE TABLE t (id int)",
        "ALTER TABLE t ADD COLUMN x int",
        "TRUNCATE TABLE t",
        "SELECT * FROM t",
        "BEGIN",
        "COMMIT",
        "ROLLBACK",
        "FOO BAR BAZ",
        "UPDATE [dbo].[Users] SET [Name] = N'O''Brien' WHERE [Id] = 1",
        "SELECT * FROM [unclosed WHERE x = 1",
        "UPDATE \"T\" SET \"A\" = 'x''y' WHERE \"B\" = E'a\\'b'",
        "UPDATE `t` SET `a` = 1 /* comment */ WHERE `id` = 2",
        "SELECT 'unterminated",
        "SELECT \"unterminated",
        "SELECT [unterminated",
        "-- leading comment\nUPDATE t SET a = 1",
        "/* block */ DELETE FROM a JOIN b ON a.id = b.id WHERE a.x = 1",
        "UPDATE t1, t2 SET t1.a = t2.b WHERE t1.id = t2.id",
        "DELETE FROM t USING u WHERE t.id = u.id",
        "UPDATE t SET a = 1; DROP TABLE t;",
    ];
    for s in sqls {
        let c = db_policy::classify(s);
        let _ = (c.risk.as_str(), c.dangerous, c.statements);
    }

    assert_eq!(db_policy::operator_of(None), None);
    assert_eq!(db_policy::operator_of(Some(&json!({}))), None);
    assert_eq!(
        db_policy::operator_of(Some(&json!({"id": "u1"}))),
        Some("u1".into())
    );
    assert_eq!(
        db_policy::operator_of(Some(&json!({"id": 42}))),
        Some("42".into())
    );
    assert_eq!(db_policy::operator_of(Some(&json!({"id": true}))), None);
    assert_eq!(db_policy::operator_of(Some(&json!({"id": null}))), None);

    let sql = "SELECT '🚀中文é' AS s, 'a\\'b' AS t /* cmt */ FROM t WHERE password = 'secret1' AND token='tok2'";
    let red = db_policy::redact_sql(sql);
    assert!(!red.contains("secret1") && !red.contains("tok2"), "{red}");
    assert!(red.contains("***"), "{red}");
    let long_sql = format!("SELECT '{}'", "x".repeat(600));
    let _ = db_policy::redact_sql(&long_sql);
}

#[test]
fn db_access_yaml_and_validate_error_branches() {
    use db_policy::{DbAccess, DbAccessSection, Enforce};
    assert!(serde_yaml::from_str::<DbAccessSection>("just-a-string").is_err());
    assert!(serde_yaml::from_str::<DbAccessSection>("\"\": {}").is_err());
    assert!(serde_yaml::from_str::<DbAccessSection>("defaults: {enforce: banana}").is_err());
    assert!(serde_yaml::from_str::<DbAccessSection>("defaults: {enforce: 7}").is_err());
    let sec: DbAccessSection = serde_yaml::from_str(
        "defaults:\n  enforce: warn\n  read_only: true\ndb2:\n  enforce: deny\n  read_only: false\n",
    )
    .unwrap();
    assert_eq!(sec.policy_for("db2").enforce, Enforce::Deny);
    assert_eq!(sec.policy_for("other").enforce, Enforce::Warn);

    let mut d = DbAccess {
        dangerous_confirm_token: Some("".into()),
        ..Default::default()
    };
    assert!(
        d.validate("default")
            .unwrap_err()
            .contains("non-empty token")
    );
    d.dangerous_confirm_token = Some("tok".into());
    for n in [Some(0u32), Some(999_999_999)] {
        d.max_rows = n;
        let _ = d.validate("default");
    }
}

#[test]
fn guard_strip_literals_extract_tables_and_param_is_tenant() {
    let sql = r#"SELECT * FROM a.b AS t1, c AS t2 JOIN d.t3 ON t1.id = t3.id WHERE x = 'it''s' AND y = "a""b" AND z = [dbo].[col]"#;
    let tabs = guard::extract_tables(sql);
    assert!(tabs.iter().any(|t| t.contains("b")), "{tabs:?}");
    let _ = guard::extract_tables(
        "SELECT * FROM t AS a, u AS b JOIN v AS c ON a.id=b.id WHERE t IN (SELECT t FROM w)",
    );
    let _ = guard::extract_tables("SELECT * FROM t AS, u JOIN x y, z");
    let _ = guard::extract_tables("");

    let stripped = guard::strip_literals(
        "SELECT 'a\\'b''c' AS s, \"d\\\"e\"\"f\" AS d, [g'h] AS b, `i\\`j` AS k FROM t -- comment\n /* blk */ WHERE x = 1",
    );
    assert!(stripped.starts_with("SELECT "), "{stripped}");
    let _ = guard::strip_literals("SELECT 'unclosed, \"u2, [u3, `u4");
    let _ = guard::strip_literals("SELECT /* unclosed");
    let _ = guard::strip_literals("SELECT '中文🚀' FROM \"表🚀\" WHERE x = 'é'");

    assert!(guard::param_is_tenant(&json!("42"), "42"));
    assert!(guard::param_is_tenant(&json!(42), "42"));
    assert!(guard::param_is_tenant(&json!({"$oj$u64": "42"}), "42"));
    assert!(!guard::param_is_tenant(&json!("43"), "42"));
    assert!(!guard::param_is_tenant(&json!(true), "42"));
}

async fn run_crypto(jwt: Option<Arc<JwtCfg>>, src: &str) -> Value {
    let bridge = Bridge::with_dbs_and_loader(
        Default::default(),
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
        None,
        Extras {
            jwt,
            ..Default::default()
        },
    );
    let pool = RuntimePool::new(bridge.stable(), false, Arc::new(KillSwitch::default()));
    let mut rt = pool.checkout().await.unwrap();
    run_to_completion(&mut rt, "crypto_extra.js", src.to_string())
        .await
        .unwrap();
    let state = super::runtime::op_state(&rt);
    let g = state.borrow();
    serde_json::from_slice(&g.borrow::<ReqState>().response.clone().unwrap()).unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn crypto_jwt_and_aes_error_and_alg_branches() {
    for alg in ["HS384", "HS512"] {
        let jwt = Arc::new(JwtCfg {
            secret: "0123456789abcdef-secret".into(),
            alg: alg.into(),
            access_secs: 120,
            refresh_secs: 600,
        });
        let v = run_crypto(Some(jwt),
            r#"(async () => {
              const errs = {};
              const t = (k, fn) => { try { errs[k] = fn(); } catch (e) { errs[k] = "E:" + String(e.message ?? e); } };
              const tok = jwt.sign({sub: "u1", roles: ["r"], claims: {tenant: "t1"}, ttl_secs: 60});
              const claims = jwt.verify(tok);
              const access = jwt.accessDuration;
              const refresh = jwt.refreshDuration;
              t("claimsNum", () => jwt.sign({sub: "u1", claims: 5}));
              t("reserved", () => jwt.sign({sub: "u1", claims: {exp: 1}}));
              t("ttlBad", () => jwt.sign({sub: "u1", ttl_secs: -5}));
              t("subBad", () => jwt.sign({sub: 99}));
              t("verifyBad", () => jwt.verify("not.a.jwt"));

              const k16 = "00112233445566778899aabbccddeeff";
              const k24 = "00".repeat(24);
              const ct = crypto.aesGcmEncrypt("hello rocket", k16);
              const pt = crypto.aesGcmDecrypt(ct, k16);
              const unpadded = ct.replace(/=+$/, "");
              const pt2 = crypto.aesGcmDecrypt("  " + unpadded + "\n", k16);
              const tampered = (ct.startsWith("A") ? "B" : "A") + ct.slice(1);
              t("tamper", () => crypto.aesGcmDecrypt(tampered, k16));
              t("badKey", () => crypto.aesGcmEncrypt("x", "@@@not-key"));
              t("k24", () => crypto.aesGcmEncrypt("x", k24));
              t("k24dec", () => crypto.aesGcmDecrypt(ct, k24));
              t("badB64", () => crypto.aesGcmDecrypt("@@@@", k16));
              t("shortCt", () => crypto.aesGcmDecrypt("aGVsbG8=", k16));
              return json.ok({claims, access, refresh, pt, pt2, errs});
            })();"#).await;
        assert_eq!(v["code"], 0, "{alg}: {v}");
        let d = &v["data"];
        assert_eq!(d["claims"]["sub"], "u1");
        assert_eq!(d["claims"]["tenant"], "t1");
        assert_eq!(d["access"], 120);
        assert_eq!(d["refresh"], 600);
        assert_eq!(d["pt"], "hello rocket");
        assert_eq!(d["pt2"], "hello rocket");
        for k in [
            "claimsNum",
            "reserved",
            "ttlBad",
            "subBad",
            "verifyBad",
            "tamper",
            "badKey",
            "k24",
            "k24dec",
            "badB64",
            "shortCt",
        ] {
            assert!(d["errs"][k].as_str().unwrap().starts_with("E:"), "{k}: {d}");
        }
    }

    let v = run_crypto(
        None,
        r#"(async () => {
          const m = [];
          try { jwt.verify("x"); } catch (e) { m.push(String(e.message)); }
          try { jwt.accessDuration; } catch (e) { m.push(String(e.message)); }
          try { jwt.sign({sub:"u"}); } catch (e) { m.push(String(e.message)); }
          return json.ok(m);
        })();"#,
    )
    .await;
    assert_eq!(v["data"].as_array().unwrap().len(), 3);
    assert!(
        v["data"][0]
            .as_str()
            .unwrap()
            .contains("jwt not configured")
    );

    let cfg = crate::config::AuthCfg {
        refresh_token_duration: "bogus".into(),
        ..Default::default()
    };
    let e = JwtCfg::from_auth_cfg(&cfg).map(|_| ()).unwrap_err();
    assert!(e.contains("auth.refresh_token_duration"), "{e}");
}
