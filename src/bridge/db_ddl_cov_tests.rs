use super::*;
use serde_json::json;

#[test]
fn ddl_diff_rich_alter_mysql_and_pg_covers_statement_pipeline() {
    let from = json!({
        "columns": [
            {"name":"old_nm","nativeType":"VARCHAR(32)","nullable":true,"comment":"oldc"},
            {"name":"drop_me","nativeType":"INT","nullable":true},
            {"name":"chg","nativeType":"INT","nullable":true,"default":"1"},
            {"name":"id_col","nativeType":"BIGINT","nullable":false,"identity":"always"},
            {"name":"pos_b","nativeType":"INT","nullable":true},
            {"name":"pos_a","nativeType":"INT","nullable":true}
        ],
        "constraints": [
            {"name":"pk_old","type":"pk","definition":"PRIMARY KEY (old_nm)"},
            {"name":"uq_chg","type":"uq","definition":"UNIQUE (chg)"},
            {"name":"ck_del","type":"ck","definition":"chk > 0"}
        ],
        "indexes": [
            {"name":"ix_del","columns":["drop_me"]},
            {"name":"ix_chg","columns":["chg"]},
            {"name":"ix_pk","columns":["old_nm"],"primary":true}
        ],
        "foreignKeys": [
            {"name":"fk_del","columns":["chg"],"refTable":"r1","refColumns":["id"]},
            {"name":"fk_chg","columns":["old_nm"],"refTable":"r1","refColumns":["id"]}
        ]
    });
    let to = json!({
        "columns": [
            {"name":"pos_a","nativeType":"INT","nullable":true},
            {"name":"pos_b","nativeType":"INT","nullable":true},
            {"name":"new_nm","previousName":"old_nm","nativeType":"VARCHAR(64)","nullable":false,"default":"'x'","comment":"newc"},
            {"name":"chg","nativeType":"BIGINT","nullable":false,"default":"2","identity":"byDefault"},
            {"name":"id_col","nativeType":"BIGINT","nullable":false,"identity":null},
            {"name":"added1","nativeType":"TEXT","nullable":false,"default":"''","identity":"always"},
            {"name":"added2","nativeType":"INT","nullable":true}
        ],
        "constraints": [
            {"name":"uq_chg","type":"uq","definition":"UNIQUE (chg, pos_a)"},
            {"name":"ck_new","type":"ck","definition":"pos_a >= 0"}
        ],
        "indexes": [
            {"name":"ix_chg","columns":["pos_b","chg"],"unique":true},
            {"name":"ix_new","columns":["pos_a"]}
        ],
        "foreignKeys": [
            {"name":"fk_chg","columns":["new_nm"],"refTable":"r2","refColumns":["code"]},
            {"name":"fk_new","columns":["pos_b"],"refTable":"r3","refColumns":["id"]}
        ]
    });
    for d in [Dialect::MySql, Dialect::Postgres] {
        let mut spec = json!({
            "objectType":"table","name":"t1","schema":"app",
            "previousName":"t_old",
            "from": from, "to": to
        });
        if d == Dialect::MySql {
            for side in ["from", "to"] {
                for c in spec[side]["columns"].as_array_mut().unwrap() {
                    c.as_object_mut().unwrap().remove("identity");
                }
            }
        }
        let out = ddl_diff(d, &spec).unwrap();
        let stmts = out["statements"].as_array().unwrap();
        assert!(stmts.len() > 15, "{d:?}: {}", out["statements"]);
        let joined = stmts
            .iter()
            .filter_map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("RENAME"), "{joined}");
        assert!(
            joined.contains("FOREIGN KEY") || joined.contains("foreign key"),
            "{joined}"
        );
        assert!(out["diff"]["columns"]["renamed"].is_array());
    }
}

#[test]
fn ddl_diff_create_tails_options_and_validation_errors() {
    let my_create = json!({
        "objectType":"table","name":"tc",
        "from": null,
        "to": {
            "columns":[
                {"name":"id","nativeType":"BIGINT","primaryKey":true,"nullable":false},
                {"name":"nm","nativeType":"VARCHAR(20)","nullable":false,"default":"'a'","comment":"n"}
            ],
            "constraints":[{"name":"ck1","type":"ck","definition":"nm <> ''"}],
            "indexes":[{"name":"ix1","columns":["nm"],"unique":true}],
            "foreignKeys":[{"name":"fk1","columns":["id"],"refTable":"t0","refColumns":["id"]}],
            "options":{"engine":"InnoDB","charset":"utf8mb4","collate":"utf8mb4_bin","comment":"ct"},
            "partitionBy":"HASH(id)"
        }
    });
    let out = ddl_diff(Dialect::MySql, &my_create).unwrap();
    let j = out["statements"].to_string();
    assert!(
        j.contains("ENGINE=InnoDB") && j.contains("PARTITION BY HASH(id)"),
        "{j}"
    );
    assert!(ddl_diff(Dialect::Postgres, &my_create).is_err());
    assert!(ddl_diff(Dialect::MySql, &json!({"objectType":"table","name":"t","from":null,"to":{"columns":[{"name":"a","nativeType":"INT"}],"options":{"bogus":123}}})).is_err());
    assert!(ddl_diff(Dialect::MySql, &json!({"objectType":"table","name":"t","from":null,"to":{"columns":[{"name":"a","nativeType":"INT"}],"options":{"engine":123}}})).is_err());

    let base_from = json!({"objectType":"table","name":"t","from":{"columns":[{"name":"a","nativeType":"INT"},{"name":"b","nativeType":"INT"}]}});
    for to_cols in [
        json!([{"name":"x","nativeType":"INT","previousName":"ghost"}]),
        json!([{"name":"x","nativeType":"INT","previousName":"a"},{"name":"y","nativeType":"INT","previousName":"a"}]),
        json!([{"name":"b","nativeType":"INT","previousName":"a"},{"name":"a","nativeType":"INT","previousName":"b"}]),
        json!([{"name":"b","nativeType":"INT","previousName":"a"}]),
        json!([{"name":"a","nativeType":"INT"},{"name":"c","nativeType":"INT","previousName":"a"}]),
    ] {
        let mut s = base_from.clone();
        s["to"] = json!({"columns": to_cols});
        assert!(ddl_diff(Dialect::Postgres, &s).is_err(), "{s}");
    }

    for bad_cols in [
        json!("not-array"),
        json!([{"nativeType":"INT"}]),
        json!([{"name":"a"}]),
        json!([{"name":"a","nativeType":"INT; DROP TABLE x"}]),
        json!([{"name":"a","nativeType":"INT","default":"1; x"}]),
        json!([{"name":"a","nativeType":"INT","previousName":"bad\u{1}"}]),
    ] {
        assert!(
            ddl_diff(
                Dialect::Postgres,
                &json!({"objectType":"table","name":"t","from":null,"to":{"columns":bad_cols}})
            )
            .is_err(),
            "{bad_cols}"
        );
    }
    for bad_cons in [
        json!([{"type":"pk","definition":"x"}]),
        json!([{"name":"c1","type":"bad","definition":"x"}]),
        json!([{"name":"c1","definition":"x"}]),
        json!([{"name":"c1","type":"ck","definition":"a;b"}]),
        json!([{"name":"c1","type":"ck","definition":"x","columns":[1]}]),
    ] {
        assert!(ddl_diff(Dialect::Postgres, &json!({"objectType":"table","name":"t","from":null,"to":{"columns":[{"name":"a","nativeType":"INT"}],"constraints":bad_cons}})).is_err(), "{bad_cons}");
    }
    assert!(validate_statement_body("f", "a\u{0}b").is_err());
    assert!(validate_statement_body("f", &"x".repeat(65 * 1024)).is_err());
    assert!(validate_statement_body("f", "a;\nb").is_ok());
    assert!(
        fk_add_sql(
            Dialect::MySql,
            "t",
            &json!({"name":"f","columns":[],"refColumns":[]})
        )
        .is_err()
    );
    assert!(
        fk_add_sql(
            Dialect::MySql,
            "t",
            &json!({"name":"f","columns":["a"],"refColumns":["id"]})
        )
        .is_err()
    );
    assert!(quote_ident(Dialect::Postgres, "a\u{2}b").is_err());
    assert!(check_fragment("a;b").is_err());
}

#[test]
fn ddl_diff_object_non_table_types_all_arms() {
    let d = Dialect::Postgres;
    let m = Dialect::MySql;
    let view_create = json!({"objectType":"view","name":"v1","schema":"s","from":null,"to":{"definition":"SELECT 1"}});
    assert!(
        ddl_diff(d, &view_create).unwrap()["statements"][0]
            .as_str()
            .unwrap()
            .contains("CREATE VIEW")
    );
    assert!(ddl_diff(m, &json!({"objectType":"view","name":"v1","from":{"definition":"SELECT 1"},"to":{"definition":"SELECT 2"}})).is_ok());
    assert!(ddl_diff(d, &json!({"objectType":"view","name":"v1","from":{"definition":"SELECT 1"},"to":{"definition":"SELECT 2"}})).unwrap()["statements"][0].as_str().unwrap().starts_with("CREATE OR REPLACE VIEW"));
    assert!(ddl_diff(d, &json!({"objectType":"view","name":"v1","from":{"definition":"SELECT 1"},"to":{"definition":"SELECT 1"}})).unwrap()["statements"].as_array().unwrap().is_empty());
    assert!(
        ddl_diff(
            m,
            &json!({"objectType":"index","name":"ix","from":{"table":"t"},"to":null})
        )
        .is_ok()
    );
    assert!(
        ddl_diff(
            m,
            &json!({"objectType":"index","name":"ix","from":{},"to":null})
        )
        .is_err()
    );
    assert!(
        ddl_diff(
            d,
            &json!({"objectType":"index","name":"ix","from":{},"to":null})
        )
        .is_ok()
    );
    assert!(
        ddl_diff(
            d,
            &json!({"objectType":"sequence","name":"sq","from":{},"to":null})
        )
        .is_ok()
    );
    assert!(
        ddl_diff(
            m,
            &json!({"objectType":"sequence","name":"sq","from":{},"to":null})
        )
        .is_err()
    );
    assert!(ddl_diff(d, &json!({"objectType":"routine","name":"r","from":{"type":"procedure","args":"INT"},"to":null})).is_ok());
    assert!(
        ddl_diff(
            d,
            &json!({"objectType":"routine","name":"r","from":{"args":"INT"},"to":null})
        )
        .is_ok()
    );
    assert!(
        ddl_diff(
            d,
            &json!({"objectType":"routine","name":"r","from":{"type":"function"},"to":null})
        )
        .is_err()
    );
    assert!(
        ddl_diff(
            d,
            &json!({"objectType":"routine","name":"r","from":{"type":"agg"},"to":null})
        )
        .is_err()
    );
    assert!(
        ddl_diff(
            m,
            &json!({"objectType":"routine","name":"r","from":{"type":"function"},"to":null})
        )
        .is_ok()
    );
    assert!(
        ddl_diff(
            d,
            &json!({"objectType":"trigger","name":"tr","from":{},"to":null})
        )
        .is_ok()
    );
    assert!(ddl_diff(d, &json!({"objectType":"index","name":"ix","from":{"definition":"a"},"to":{"definition":"b"}})).is_err());
    assert!(
        ddl_diff(
            d,
            &json!({"objectType":"view","name":"v","from":{"definition":"a"},"to":{"definition":1}})
        )
        .is_err()
    );
    assert!(
        ddl_diff(
            d,
            &json!({"objectType":"view","name":"v","from":null,"to":null})
        )
        .is_err()
    );
    assert!(ddl_diff(d, &json!({"objectType":"bad","name":"v"})).is_err());
    assert!(ddl_diff(d, &json!({"objectType":"table","to":{}})).is_err());
    assert!(ddl_diff(d, &json!({"objectType":"table","name":"t"})).is_err());
    assert!(ddl_diff(d, &json!({"objectType":"table","name":"t","to":null})).is_err());
    assert!(ddl_diff(d, &json!({"objectType":"table","name":"t","schema":"bad\u{1}","from":null,"to":{"columns":[]}})).is_err());
}
