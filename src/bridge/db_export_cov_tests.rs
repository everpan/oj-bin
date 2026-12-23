use super::*;
use crate::bridge::blob::{BlobBackend, LocalBlob, registry_with_default};
use std::time::Duration;

#[test]
fn csv_cell_and_encoder_line_endings() {
    assert_eq!(csv_cell(&serde_json::Value::Null), "");
    assert_eq!(csv_cell(&serde_json::json!("s")), "s");
    assert_eq!(csv_cell(&serde_json::json!(12)), "12");
    let mut enc = Encoder::Csv { header_done: false };
    let mut buf = Vec::new();
    enc.push(&serde_json::json!({"b": null, "a": "x,y"}), &mut buf);
    let first = String::from_utf8_lossy(&buf).into_owned();
    assert!(first.contains("\r\n"), "{first}");
    let before = buf.len();
    let n = enc.push(&serde_json::json!(123), &mut buf);
    assert_eq!(n as usize, 2);
    assert_eq!(buf.len() - before, 2);
    let mut jenc = Encoder::Jsonl;
    let mut jbuf = Vec::new();
    assert!(jenc.push(&serde_json::json!({"k":1}), &mut jbuf) > 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn export_reaper_sweeps_expired_blob_and_idempotent_arm() {
    let dir = tempfile::tempdir().unwrap();
    let local = LocalBlob::new(dir.path(), "/v1/api").unwrap();
    local.put("dead.jsonl", b"expired", None).await.unwrap();
    let path = dir.path().join("dead.jsonl");
    assert!(path.exists());
    let blobs = registry_with_default(Arc::new(local));

    let reg = Arc::new(ExportRegistry::new(
        &crate::bridge::db_policy::DbExportSection::default(),
    ));
    lock(&reg.ledger).insert("dead.jsonl".to_string(), 1u64);
    lock(&reg.ledger).insert("never-exists-on-disk.jsonl".to_string(), 1u64);
    let keep = Arc::new(tokio::sync::Notify::new());
    keep.notify_one();
    tokio::time::timeout(Duration::from_secs(1), ExportRegistry::wait_cancel(&keep))
        .await
        .unwrap();

    reg.arm_reaper(
        blobs.clone(),
        Duration::from_millis(5),
        Duration::from_millis(1),
    );
    reg.arm_reaper(
        blobs.clone(),
        Duration::from_millis(5),
        Duration::from_millis(1),
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        if tokio::fs::metadata(&path).await.is_err() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        tokio::fs::metadata(&path).await.is_err(),
        "expired blob was not swept"
    );
}
