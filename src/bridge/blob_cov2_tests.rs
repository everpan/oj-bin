use super::*;

struct DummyBlob;

#[async_trait]
impl BlobBackend for DummyBlob {
    async fn put(&self, _k: &str, _b: &[u8], _ct: Option<&str>) -> BridgeResult<()> {
        Ok(())
    }
    async fn get(&self, _k: &str) -> BridgeResult<Vec<u8>> {
        Ok(b"0123456789".to_vec())
    }
    async fn del(&self, _k: &str) -> BridgeResult<()> {
        Ok(())
    }
    async fn url(&self, k: &str) -> BridgeResult<String> {
        Ok(format!("http://x/{k}"))
    }
    async fn upload_url(&self, _k: &str, _op: &str) -> BridgeResult<serde_json::Value> {
        Ok(serde_json::json!({}))
    }
    async fn content_type(&self, _k: &str) -> BridgeResult<Option<String>> {
        Ok(Some("text/plain".into()))
    }
    async fn serve(&self, k: &str) -> BridgeResult<BlobServed> {
        Ok(BlobServed::Bytes(self.get(k).await?, None))
    }
}

#[tokio::test(flavor = "current_thread")]
async fn dummy_blob_default_trait_methods_and_abi11_fallbacks() {
    let b = DummyBlob;
    assert!(b.put_stream_open("k", None).await.is_err());
    assert!(b.put_stream_chunk(1, b"x").await.is_err());
    assert!(b.put_stream_finish(1).await.is_err());
    assert!(b.put_stream_abort(1).await.is_err());
    assert_eq!(b.filename("k").await.unwrap(), None);
    b.put_stream_filename(1, "a.txt").await.unwrap();
    b.set_filename("k", "a.txt").await.unwrap();
    b.copy("a", "a").await.unwrap();
    b.copy("a", "b").await.unwrap();
    b.move_to("a", "a").await.unwrap();
    b.move_to("a", "b").await.unwrap();
    assert_eq!(b.read_range("k", 2, 4).await.unwrap(), b"2345".to_vec());
    assert_eq!(b.read_range("k", 999, 4).await.unwrap(), b"".to_vec());
    assert!(!b.multipart_supported());
    let opts = crate::bridge::blob_meta::ListOpts {
        prefix: String::new(),
        delimiter: String::new(),
        max_keys: 10,
        cursor: None,
        include_versions: false,
    };
    assert!(b.list(&opts).await.is_err());
    assert!(b.buckets().await.is_err());
    assert!(b.bucket_info("b").await.is_err());
    assert!(b.metadata("k").await.is_err());
    assert!(b.versions("k").await.is_err());
    assert!(b.url_ex("k", &serde_json::json!({})).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_blob_streams_sidecars_copy_move_range_and_meta() {
    let dir = tempfile::tempdir().unwrap();
    let lb = LocalBlob::new(dir.path(), "http://h/").unwrap();
    let named = LocalBlob::named("second", &dir.path().join("second-root"), "http://h").unwrap();
    assert!(named.url("a").await.is_err());

    lb.put("dir/a.txt", b"hello world", Some("text/custom"))
        .await
        .unwrap();
    assert_eq!(lb.get("dir/a.txt").await.unwrap(), b"hello world".to_vec());
    assert_eq!(
        lb.content_type("dir/a.txt").await.unwrap().as_deref(),
        Some("text/custom")
    );
    lb.put("b.bin", b"0123456789", None).await.unwrap();
    assert!(matches!(
        lb.serve("b.bin").await.unwrap(),
        BlobServed::Bytes(_, _)
    ));
    assert_eq!(
        lb.url("dir/a.txt").await.unwrap(),
        "http://h/blob/dir/a.txt"
    );
    assert!(lb.upload_url("dir/a.txt", "PUT").await.is_err());
    assert_eq!(lb.filename("dir/a.txt").await.unwrap(), None);
    lb.set_filename("dir/a.txt", "orig.txt").await.unwrap();
    assert_eq!(
        lb.filename("dir/a.txt").await.unwrap().as_deref(),
        Some("orig.txt")
    );

    lb.copy("dir/a.txt", "sub/deep/c.txt").await.unwrap();
    lb.copy("dir/a.txt", "dir/a.txt").await.unwrap();
    assert!(lb.copy("nope", "dst").await.is_err());
    lb.move_to("b.bin", "dir/b2.bin").await.unwrap();
    lb.move_to("dir/b2.bin", "dir/b3.bin").await.unwrap();
    lb.move_to("dir/b3.bin", "dir/b3.bin").await.unwrap();
    assert!(lb.move_to("nope2", "dir/x").await.is_err());
    assert_eq!(lb.get("dir/b3.bin").await.unwrap(), b"0123456789".to_vec());

    assert_eq!(
        lb.read_range("dir/a.txt", 3, 100).await.unwrap(),
        b"lo world".to_vec()
    );
    assert_eq!(
        lb.read_range("dir/a.txt", 500, 10).await.unwrap(),
        b"".to_vec()
    );
    assert!(lb.read_range("nope-rr", 0, 1).await.is_err());

    let id = lb
        .put_stream_open("st/big.txt", Some("text/stream"))
        .await
        .unwrap();
    lb.put_stream_filename(id, "orig-stream.txt").await.unwrap();
    lb.put_stream_chunk(id, b"aaa").await.unwrap();
    lb.put_stream_chunk(id, b"bbb").await.unwrap();
    lb.put_stream_finish(id).await.unwrap();
    assert_eq!(lb.get("st/big.txt").await.unwrap(), b"aaabbb".to_vec());
    assert_eq!(
        lb.content_type("st/big.txt").await.unwrap().as_deref(),
        Some("text/stream")
    );
    assert_eq!(
        lb.filename("st/big.txt").await.unwrap().as_deref(),
        Some("orig-stream.txt")
    );
    assert!(lb.put_stream_abort(id).await.is_err());
    assert!(lb.put_stream_finish(id).await.is_err());
    assert!(lb.put_stream_chunk(id, b"x").await.is_err());

    assert!(lb.put_stream_filename(99999, "x").await.is_err());
    assert!(lb.put_stream_chunk(99999, b"x").await.is_err());
    assert!(lb.put_stream_finish(99999).await.is_err());
    lb.put_stream_abort(99999).await.unwrap();

    let id2 = lb.put_stream_open("st/abort.txt", None).await.unwrap();
    lb.put_stream_chunk(id2, b"zz").await.unwrap();
    lb.put_stream_abort(id2).await.unwrap();
    assert!(lb.get("st/abort.txt").await.is_err());

    lb.put("blocker", b"f", None).await.unwrap();
    let idf = lb.put_stream_open("blocker/child.txt", None).await.unwrap();
    lb.put_stream_chunk(idf, b"q").await.unwrap();
    assert!(lb.put_stream_finish(idf).await.is_err());

    for i in 0..(FINISHED_TOMBSTONE_CAP + 2) {
        let tid = lb
            .put_stream_open(&format!("tomb/{i}.txt"), None)
            .await
            .unwrap();
        lb.put_stream_finish(tid).await.unwrap();
    }

    let opts = crate::bridge::blob_meta::ListOpts {
        prefix: String::new(),
        delimiter: "/".into(),
        max_keys: 100,
        cursor: None,
        include_versions: false,
    };
    let page = lb.list(&opts).await.unwrap();
    assert!(!page.objects.is_empty());
    let bad_opts = crate::bridge::blob_meta::ListOpts {
        cursor: Some(crate::bridge::blob_meta::Cursor::S3 { token: "t".into() }),
        ..opts
    };
    assert!(lb.list(&bad_opts).await.is_err());
    assert!(lb.metadata("dir/a.txt").await.unwrap()["size"] == serde_json::json!(11));
    assert!(lb.metadata("missing-meta").await.is_err());
    assert!(lb.buckets().await.unwrap()["buckets"].is_array());
    assert!(lb.bucket_info("default").await.unwrap()["versioning"] == serde_json::json!("Unknown"));
    assert!(lb.versions("dir/a.txt").await.unwrap()["versions"].is_array());
    assert!(
        lb.url_ex("", &serde_json::json!({"kind":"caps"}))
            .await
            .is_ok()
    );
    assert!(
        lb.url_ex("dir/a.txt", &serde_json::json!({"expiresIn":60}))
            .await
            .is_err()
    );
    lb.del("dir/a.txt").await.unwrap();
    lb.del("dir/a.txt").await.unwrap();
}
