use super::*;

#[tokio::test(flavor = "current_thread")]
async fn local_blob_full_lifecycle_and_registry_paths() {
    let dir = tempfile::tempdir().unwrap();
    let b = LocalBlob::new(dir.path(), "http://host/api/").unwrap();
    assert_eq!(b.url("a.txt").await.unwrap(), "http://host/api/blob/a.txt");
    let named = LocalBlob::named("other", dir.path(), "http://host/api/").unwrap();
    assert!(named.url("a.txt").await.is_err());
    assert!(b.upload_url("a.txt", "PUT").await.is_err());

    assert!(valid_key("a/b.txt"));
    assert!(!valid_key(""));
    assert!(!valid_key("/lead"));
    assert!(!valid_key("a//b"));
    assert!(!valid_key("a/./b"));
    assert!(!valid_key("a/../b"));
    assert!(!valid_key("a\\b"));

    b.put("sub/a.txt", b"hello world", Some("application/custom"))
        .await
        .unwrap();
    assert_eq!(
        b.content_type("sub/a.txt").await.unwrap().as_deref(),
        Some("application/custom")
    );
    b.set_filename("sub/a.txt", "orig name.txt").await.unwrap();
    assert_eq!(
        b.filename("sub/a.txt").await.unwrap().as_deref(),
        Some("orig name.txt")
    );

    assert_eq!(b.get("sub/a.txt").await.unwrap(), b"hello world");
    assert_eq!(b.read_range("sub/a.txt", 6, 5).await.unwrap(), b"world");
    assert_eq!(b.read_range("sub/a.txt", 100, 5).await.unwrap(), b"");

    b.copy("sub/a.txt", "copy.md").await.unwrap();
    assert_eq!(
        b.content_type("copy.md").await.unwrap().as_deref(),
        Some("application/custom")
    );
    b.copy("copy.md", "copy.md").await.unwrap();
    b.move_to("copy.md", "copy2.md").await.unwrap();
    b.move_to("copy2.md", "sub/deep/moved.bin").await.unwrap();
    assert!(b.get("copy.md").await.is_err());
    assert_eq!(
        b.content_type("sub/deep/moved.bin")
            .await
            .unwrap()
            .as_deref(),
        Some("application/custom")
    );

    b.put("sub/a.txt", b"hello", Some("text/plain"))
        .await
        .unwrap();
    assert_eq!(
        b.content_type("sub/a.txt").await.unwrap().as_deref(),
        Some("text/plain")
    );
    b.del("nonexistent.txt").await.unwrap();

    match b.serve("sub/a.txt").await.unwrap() {
        BlobServed::Bytes(data, ct) => {
            assert_eq!(data, b"hello");
            assert_eq!(ct.as_deref(), Some("text/plain"));
        }
        BlobServed::Redirect(_) => panic!("unexpected redirect"),
    }

    let uid = b
        .put_stream_open("up/data.json", Some("application/vnd.custom"))
        .await
        .unwrap();
    b.put_stream_filename(uid, "data orig.json").await.unwrap();
    b.put_stream_chunk(uid, br#"{"a":"#).await.unwrap();
    b.put_stream_chunk(uid, b"1}").await.unwrap();
    b.put_stream_finish(uid).await.unwrap();
    assert_eq!(b.get("up/data.json").await.unwrap(), br#"{"a":1}"#);
    assert_eq!(
        b.filename("up/data.json").await.unwrap().as_deref(),
        Some("data orig.json")
    );
    assert_eq!(
        b.content_type("up/data.json").await.unwrap().as_deref(),
        Some("application/vnd.custom")
    );
    assert!(
        b.put_stream_abort(uid).await.is_err(),
        "finished upload abort must fail"
    );
    assert!(
        b.put_stream_abort(999_999).await.is_ok(),
        "unknown upload abort idempotent"
    );
    assert!(b.put_stream_chunk(888_888, b"x").await.is_err());
    let uid2 = b.put_stream_open("up/two.txt", None).await.unwrap();
    b.put_stream_chunk(uid2, b"z").await.unwrap();
    b.put_stream_finish(uid2).await.unwrap();
    assert!(b.put_stream_finish(uid2).await.is_err());
    let uid3 = b.put_stream_open("up/abort.txt", None).await.unwrap();
    b.put_stream_chunk(uid3, b"tmp").await.unwrap();
    b.put_stream_abort(uid3).await.unwrap();

    assert!(b.put("../bad", b"x", None).await.is_err());
    assert!(b.get("../bad").await.is_err());
    assert!(b.copy("../bad", "ok").await.is_err());
    let opts = crate::bridge::blob_meta::ListOpts {
        prefix: "".into(),
        delimiter: "".into(),
        max_keys: 100,
        cursor: None,
        include_versions: false,
    };
    let _ = b.list(&opts).await;
    assert!(b.buckets().await.is_ok());
    assert!(b.bucket_info("default").await.is_ok());
    assert!(b.metadata("up/data.json").await.is_ok());
    assert!(b.metadata("missing-key.txt").await.is_err());
    assert!(b.versions("up/data.json").await.is_ok());
    assert!(
        b.url_ex("", &serde_json::json!({"kind":"caps"}))
            .await
            .is_ok()
    );

    let mut reg = BlobRegistry::new();
    let arc: std::sync::Arc<dyn BlobBackend> =
        std::sync::Arc::new(LocalBlob::new(dir.path(), "/v1/api").unwrap());
    reg.register("default", arc.clone()).unwrap();
    assert!(reg.register("default", arc.clone()).is_err());
    reg.set_default_alias("default").unwrap();
    assert!(reg.default().is_some());
    assert!(reg.get("default").is_some());
    assert_eq!(reg.names(), vec!["default".to_string()]);
}
