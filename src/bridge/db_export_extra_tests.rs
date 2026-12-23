use super::*;
use crate::bridge::{Bridge, InMemoryAccessor, InMemoryKV, SchemaRegistry};

#[test]
fn csv_line_and_sanitize_filename_cover_pure_branches() {
    let mut buf = Vec::new();
    csv_line(
        &mut buf,
        ["plain", "a,b", "x\"y", "l\nm", "r\rt", "中文"].into_iter(),
    );
    let s = String::from_utf8(buf).unwrap();
    assert_eq!(s, "plain,\"a,b\",\"x\"\"y\",\"l\nm\",\"r\rt\",中文\r\n");
    let mut empty = Vec::new();
    csv_line(&mut empty, std::iter::empty::<&str>());
    assert_eq!(empty, b"\r\n");

    assert_eq!(sanitize_filename("  a/b\\c\"d\n  "), "abcd");
    let long = "x".repeat(200);
    assert_eq!(sanitize_filename(&long).chars().count(), 128);
    assert_eq!(sanitize_filename("..\0\u{7f}.."), ".. ..".replace(' ', ""));
}

#[tokio::test(flavor = "current_thread")]
async fn export_op_reject_paths_before_blob_and_prelude() {
    let mem = Arc::new(InMemoryAccessor::new());
    let b = Bridge::with_dbs_and_loader(
        std::collections::HashMap::from([("default".to_string(), mem as _)]),
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
        None,
        crate::bridge::Extras::default(),
    );
    let cap = b.run_with(
        r#"(async () => {
          const out = {};
          const t = async (k, a) => { try { out[k] = { ok: await db.export(a) }; } catch (e) { out[k] = { err: String(e.message ?? e), cap: e.data && e.data.capability }; } };
          await t("badFmt", { sql: "select 1", format: "xlsx" });
          await t("badSql", { sql: "DROP TABLE users", format: "csv" });
          await t("badParams", { sql: "select 1 where ?", params: ["a", "b"], format: "csv" });
          await t("noBlob", { sql: "select 1", format: "csv" });
          return json.ok(out);
        })().catch(e => json.fail(500, String(e)));"#,
        Default::default(),
    ).await.unwrap();
    let v: serde_json::Value = serde_json::from_slice(&cap.body).unwrap();
    assert_eq!(v["code"], 0, "{v}");
    for k in ["badFmt", "badSql", "badParams", "noBlob"] {
        assert!(v["data"][k]["err"].is_string(), "{k}: {v}");
    }
}
