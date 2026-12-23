use super::*;
use crate::bridge::db_policy::DbImportSection;
use crate::bridge::{Bridge, BridgeResult, DataAccessor, Extras, InMemoryKV, SchemaRegistry};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

async fn sqlite_file4() -> (tempfile::TempDir, Arc<dyn DataAccessor>) {
    let dir = tempfile::tempdir().unwrap();
    let dsn = format!("sqlite://{}/t.db", dir.path().display());
    let db = crate::bridge::db_backend::DbBackendRegistry::builtin()
        .connect(&dsn, dir.path())
        .await
        .unwrap();
    (dir, db)
}

fn bridge4(
    db: Arc<dyn DataAccessor>,
    registry: SchemaRegistry,
    blobs: Option<Arc<crate::bridge::blob::BlobRegistry>>,
) -> Bridge {
    Bridge::with_dbs_and_loader(
        HashMap::from([("default".to_string(), db)]),
        Arc::new(InMemoryKV::new()),
        registry,
        false,
        None,
        Extras {
            blobs,
            import_section: Some(Arc::new(DbImportSection::default())),
            db_access: Some(Arc::new(Default::default())),
            ..Default::default()
        },
    )
}

fn users_reg() -> SchemaRegistry {
    SchemaRegistry::new().table("users", &["id"], &["id", "name"])
}

async fn import_js4(b: &Bridge, args: &str) -> Result<Value, Value> {
    let js = format!(
        r#"(async () => {{
                 const r = await db.import({args}).then(
                   (v) => ({{ ok: true, v }}),
                   (e) => ({{ ok: false, code: e.code, msg: String(e.message || e) }}));
                 json.ok(r);
               }})().catch(e => json.fail(500, String(e)));"#,
    );
    let cap = b.run_with(&js, Default::default()).await.unwrap();
    let v: Value = serde_json::from_slice(&cap.body).unwrap();
    assert_eq!(v["code"], 0, "{v}");
    if v["data"]["ok"] == true {
        Ok(v["data"]["v"].clone())
    } else {
        Err(v["data"].clone())
    }
}

async fn wait_terminal4(b: &Bridge, task_id: &str) -> Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let js = format!(
            r#"(async () => {{ const st = await db.importStatus({task_id:?}); json.ok(st); }})().catch(e => json.fail(500, String(e)));"#,
        );
        let cap = b.run_with(&js, Default::default()).await.unwrap();
        let v: Value = serde_json::from_slice(&cap.body).unwrap();
        if v["data"]["state"] != "running" {
            return v["data"].clone();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "import task hung in running"
        );
        tokio::task::yield_now().await;
    }
}

fn arg_from(v: Value) -> ImportArgs {
    serde_json::from_value::<ImportArgs>(v).unwrap()
}

#[test]
fn validate_and_columns_quota_error_arms() {
    let bad_cases = [
        json!({"table":"users","format":"xml","rows":[{"id":1}]}),
        json!({"table":"users","format":"jsonl","schema":"public","rows":[{"id":1}]}),
        json!({"table":"users","format":"jsonl","mode":"merge","rows":[{"id":1}]}),
        json!({"table":"users","format":"jsonl","onError":"ignore","rows":[{"id":1}]}),
        json!({"table":"users","format":"jsonl"}),
        json!({"table":"users","format":"jsonl","blobKey":"a","rows":[{"id":1}]}),
    ];
    for c in bad_cases {
        assert!(validate_import_args(&arg_from(c)).is_err());
    }
    let up = validate_import_args(&arg_from(
        json!({"table":"users","format":"jsonl","mode":"upsert","conflictKeys":["id"],"onError":"skip","rows":[{"id":1}]}),
    ));
    assert!(matches!(up, Ok((Mode::Upsert { .. }, true))));
}

#[tokio::test(flavor = "current_thread")]
async fn quota_and_source_open_blob_error_and_jsonl_branches() {
    let (_d, db) = sqlite_file4().await;
    db.exec_with_params(
        "create table users (id integer primary key, name text)",
        &[],
    )
    .await
    .unwrap();
    let sec = DbImportSection::default();
    let reg = users_reg();

    let a_empty = arg_from(json!({"table":"users","format":"jsonl","rows":[]}));
    assert!(import_columns_quota(&a_empty, &reg, &db, &sec).is_err());
    let a_badcol =
        arg_from(json!({"table":"users","format":"jsonl","columns":["badcol"],"rows":[{"id":1}]}));
    assert!(import_columns_quota(&a_badcol, &reg, &db, &sec).is_err());
    let a_rowkey = arg_from(
        json!({"table":"users","format":"jsonl","columns":["id"],"rows":[{"id":1,"extra":2}]}),
    );
    assert!(import_columns_quota(&a_rowkey, &reg, &db, &sec).is_err());

    let b_no_blob = bridge4(db.clone(), reg.clone(), None);
    let mut os = OpState::new(None);
    os.put(b_no_blob.stable());
    let st_rc = Rc::new(RefCell::new(os));

    let mut a_noblob = arg_from(json!({"table":"users","format":"csv","blobKey":"x.csv"}));
    assert!(
        import_source_open(&st_rc, &mut a_noblob, &[], &reg, &db, &sec)
            .await
            .is_err()
    );

    let mut a_emptyobj = arg_from(json!({"table":"users","format":"jsonl","rows":[{}]}));
    assert!(
        import_source_open(&st_rc, &mut a_emptyobj, &[], &reg, &db, &sec)
            .await
            .is_err()
    );

    let bd = tempfile::tempdir().unwrap();
    let local = crate::bridge::blob::LocalBlob::new(bd.path(), "/v1/api").unwrap();
    let blobs = crate::bridge::blob::registry_with_default(Arc::new(local));
    for (k, body) in [
        ("empty.csv", &b""[..]),
        ("nohdr.csv", &b"1,a\n2,b\n"[..]),
        ("nohdr_ok.csv", &b"1,a\n2,b\n"[..]),
        ("emptylines.jsonl", &b"\n   \n"[..]),
        ("badj.jsonl", &b"{bad\n"[..]),
        ("nonobj.jsonl", &b"[1,2]\n"[..]),
        (
            "ok.jsonl",
            &b"\n{\"id\":1,\"name\":\"a\"}\n\n{\"id\":2,\"name\":\"b\"}\n{\"id\":3,\"name\":\"c\"}"
                [..],
        ),
    ] {
        blobs.default().unwrap().put(k, body, None).await.unwrap();
    }

    let b_blob = bridge4(db.clone(), reg.clone(), Some(blobs.clone()));
    let mut os2 = OpState::new(None);
    os2.put(b_blob.stable());
    let st2 = Rc::new(RefCell::new(os2));

    let mut a_csv = arg_from(json!({"table":"users","format":"csv","blobKey":"empty.csv"}));
    assert!(
        import_source_open(&st2, &mut a_csv, &[], &reg, &db, &sec)
            .await
            .is_err()
    );
    let mut a_csv_nohdr =
        arg_from(json!({"table":"users","format":"csv","header":false,"blobKey":"nohdr.csv"}));
    assert!(
        import_source_open(&st2, &mut a_csv_nohdr, &[], &reg, &db, &sec)
            .await
            .is_err()
    );
    let mut a_csv_ok =
        arg_from(json!({"table":"users","format":"csv","header":false,"blobKey":"nohdr_ok.csv"}));
    assert!(
        import_source_open(
            &st2,
            &mut a_csv_ok,
            &["id".into(), "name".into()],
            &reg,
            &db,
            &sec
        )
        .await
        .is_ok()
    );

    for key in ["emptylines.jsonl", "badj.jsonl", "nonobj.jsonl"] {
        let mut a = arg_from(json!({"table":"users","format":"jsonl","blobKey":key}));
        assert!(
            import_source_open(&st2, &mut a, &[], &reg, &db, &sec)
                .await
                .is_err(),
            "{key} should fail"
        );
    }

    let mut a_jok = arg_from(json!({"table":"users","format":"jsonl","blobKey":"ok.jsonl"}));
    let src = import_source_open(&st2, &mut a_jok, &[], &reg, &db, &sec)
        .await
        .unwrap();
    match src {
        RowSource::Jsonl(mut s) => {
            let mut n = 0;
            loop {
                match s.next_row().await {
                    Ok(Some(_)) => n += 1,
                    Ok(None) => break,
                    Err(_) => panic!("unexpected jsonl row error"),
                }
            }
            assert_eq!(n, 3);
        }
        _ => panic!("expected jsonl source"),
    }
    let mut a_jok2 = arg_from(json!({"table":"users","format":"jsonl","blobKey":"ok.jsonl"}));
    assert!(
        import_source_open(
            &st2,
            &mut a_jok2,
            &["id".into(), "name".into()],
            &reg,
            &db,
            &sec
        )
        .await
        .is_ok()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn consumer_bad_csv_abort_skip_and_large_jsonl_window_drain() {
    let (_d, db) = sqlite_file4().await;
    db.exec_with_params(
        "create table users (id integer primary key, name text)",
        &[],
    )
    .await
    .unwrap();
    let bd = tempfile::tempdir().unwrap();
    let local = crate::bridge::blob::LocalBlob::new(bd.path(), "/v1/api").unwrap();
    let blobs = crate::bridge::blob::registry_with_default(Arc::new(local));
    let b = bridge4(db.clone(), users_reg(), Some(blobs.clone()));

    blobs
        .default()
        .unwrap()
        .put("badq.csv", b"id,name\n1,\"unterminated", None)
        .await
        .unwrap();
    let r1 = import_js4(
        &b,
        r#"{ table: "users", blobKey: "badq.csv", format: "csv", onError: "abort" }"#,
    )
    .await
    .unwrap();
    let st1 = wait_terminal4(&b, r1["taskId"].as_str().unwrap()).await;
    assert_eq!(st1["state"], json!("failed"), "{st1}");

    let r2 = import_js4(
        &b,
        r#"{ table: "users", blobKey: "badq.csv", format: "csv", onError: "skip", maxErrors: 1 }"#,
    )
    .await
    .unwrap();
    let _ = wait_terminal4(&b, r2["taskId"].as_str().unwrap()).await;

    blobs
        .default()
        .unwrap()
        .put("badcnt.csv", b"id,name\n1\n2\n3\n", None)
        .await
        .unwrap();
    let r3 = import_js4(&b, r#"{ table: "users", blobKey: "badcnt.csv", format: "csv", onError: "skip", maxErrors: 1 }"#).await.unwrap();
    let _ = wait_terminal4(&b, r3["taskId"].as_str().unwrap()).await;

    let mut big = String::new();
    for i in 1..=40 {
        big.push_str(&format!(
            "{{\"id\":{},\"name\":\"{}\"}}\n",
            i,
            "x".repeat(30000)
        ));
    }
    assert!(big.len() > 1024 * 1024);
    blobs
        .default()
        .unwrap()
        .put("big.jsonl", big.as_bytes(), None)
        .await
        .unwrap();
    let r4 = import_js4(
        &b,
        r#"{ table: "users", blobKey: "big.jsonl", format: "jsonl" }"#,
    )
    .await
    .unwrap();
    let st4 = wait_terminal4(&b, r4["taskId"].as_str().unwrap()).await;
    assert_eq!(st4["state"], json!("done"), "{st4}");

    let js_cancel = r#"(async () => {
        try { await db.importCancel("imp_nonexistent_0000"); json.ok({ ok: true }); }
        catch (e) { json.ok({ ok: false, msg: String(e.message || e) }); }
    })()"#;
    let cap = b.run_with(js_cancel, Default::default()).await.unwrap();
    let v: Value = serde_json::from_slice(&cap.body).unwrap();
    assert_eq!(v["data"]["ok"], json!(false));
    assert!(
        v["data"]["msg"]
            .as_str()
            .unwrap_or("")
            .contains("not found"),
        "{v}"
    );
    let _ = BridgeResult::<()>::Ok(());
}
