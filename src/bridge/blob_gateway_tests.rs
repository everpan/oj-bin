//! blob JS 网关全链单测（LocalBlob + Extras.blobs）：覆盖 batch/meta/dynamic op 的
//! 参数校验、成功路径与结构化错信封，不依赖 S3/外部服务。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

use super::blob::{LocalBlob, registry_with_default};
use super::runtime::{KillSwitch, RuntimePool, run_to_completion};
use super::{Bridge, Extras, InMemoryKV, ReqState, SchemaRegistry};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct BlobFx {
    bridge: Bridge,
    root: PathBuf,
}

impl BlobFx {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "oj-blob-gateway-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let local = Arc::new(LocalBlob::new(&root, "http://localhost:9778").unwrap());
        let bridge = Bridge::with_dbs_and_loader(
            Default::default(),
            Arc::new(InMemoryKV::new()),
            SchemaRegistry::new(),
            false,
            None,
            Extras {
                blobs: Some(registry_with_default(local)),
                ..Default::default()
            },
        );
        Self { bridge, root }
    }

    async fn run(&self, src: &str) -> Value {
        let pool = RuntimePool::new(self.bridge.stable(), false, Arc::new(KillSwitch::default()));
        let mut rt = pool.checkout().await.unwrap();
        run_to_completion(&mut rt, "blob_gateway.js", src.to_string())
            .await
            .unwrap();
        let op_state = super::runtime::op_state(&rt);
        let g = op_state.borrow();
        serde_json::from_slice(&g.borrow::<ReqState>().response.clone().unwrap()).unwrap()
    }
}

impl Drop for BlobFx {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn blob_batch_and_meta_gateway_roundtrip() {
    let fx = BlobFx::new();
    let v = fx
        .run(
            r#"(async () => {
              await blob.put("a.txt", new TextEncoder().encode("A"));
              await blob.put("b.txt", new TextEncoder().encode("B"));
              const list = await blob.list({});
              const meta = await blob.metadata("a.txt");
              const url = await blob.url("a.txt");
              const copied = await blob.copyBatch([{src:"a.txt", dst:"c.txt"}]);
              const moved = await blob.moveBatch([{src:"b.txt", dst:"d.txt"}]);
              const c = await blob.get("c.txt");
              const d = await blob.get("d.txt");
              const deleted = await blob.deleteBatch(["c.txt", "missing.txt"]);
              let badOpts = null;
              try { await blob.deleteBatch([], {concurrency: 99}); } catch (e) { badOpts = e.message; }
              json.ok({ list, meta, url, copied, moved, c: new TextDecoder().decode(c), d: new TextDecoder().decode(d), deleted, badOpts });
            })();"#,
        )
        .await;
    assert_eq!(v["code"], 0, "{v}");
    let d = &v["data"];
    assert_eq!(d["list"]["objects"].as_array().unwrap().len(), 2);
    assert_eq!(d["meta"]["size"], json!(1));
    assert!(d["url"].as_str().unwrap().contains("/blob/a.txt"));
    assert_eq!(d["copied"][0]["ok"], json!(true));
    assert_eq!(d["moved"][0]["ok"], json!(true));
    assert_eq!(d["c"], json!("A"));
    assert_eq!(d["d"], json!("B"));
    assert_eq!(d["deleted"].as_array().unwrap().len(), 2);
    assert!(d["badOpts"].is_string(), "empty items should reject");
}

#[tokio::test(flavor = "current_thread")]
async fn blob_batch_and_meta_parameter_errors() {
    let fx = BlobFx::new();
    let v = fx
        .run(
            r#"(async () => {
              const errs = {};
              const steps = {
                badItems: () => blob.deleteBatch("not-array"),
                emptyItems: () => blob.copyBatch([]),
                tooManyItems: () => blob.deleteBatch(new Array(1001).fill("k")),
                badBackend: () => blob("nope").get("a"),
                badListOpts: () => blob.list({maxKeys: 0}),
                badToken: () => blob.list({token: "garbage"}),
                presignLocal: () => blob.url("a", {expiresIn: 120}),
                badMetadataKey: () => blob.metadata(""),
              };
              for (const [k, fn] of Object.entries(steps)) {
                try { await fn(); errs[k] = "OK"; } catch (e) { errs[k] = String(e.message); }
              }
              json.ok(errs);
            })();"#,
        )
        .await;
    assert_eq!(v["code"], 0, "{v}");
    let errs = &v["data"];
    for k in [
        "badItems",
        "emptyItems",
        "tooManyItems",
        "badBackend",
        "badListOpts",
        "badToken",
        "presignLocal",
        "badMetadataKey",
    ] {
        assert_ne!(errs[k], json!("OK"), "{k} should reject");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn blob_dynamic_gateway_error_paths() {
    let fx = BlobFx::new();
    let v = fx
        .run(
            r#"(async () => {
              const errs = {};
              const steps = {
                noConfig: () => blob.register("dyn1", {driver:"s3", bucket:"b"}),
                unregisterUnknown: () => blob.unregister("dyn1"),
                pingUnknown: () => blob.ping("dyn1"),
                reserved: () => blob.register("default", {driver:"s3", bucket:"b"}),
              };
              for (const [k, fn] of Object.entries(steps)) {
                try { await fn(); errs[k] = "OK"; } catch (e) { errs[k] = String(e.message); }
              }
              const registered = await blob.listRegistered();
              json.ok({ errs, registered });
            })();"#,
        )
        .await;
    assert_eq!(v["code"], 0, "{v}");
    let d = &v["data"];
    assert!(d["registered"].as_array().unwrap().is_empty());
    for k in ["noConfig", "unregisterUnknown", "pingUnknown", "reserved"] {
        assert_ne!(d["errs"][k], json!("OK"), "{k} should reject");
    }
}

// ---- SSRF / 动态端点校验与错误分类（纯函数，无需插件装配） ----

#[test]
fn check_endpoint_covers_schemes_loopback_and_private_gates() {
    use super::blob_dynamic::{
        check_endpoint, classify_ping_error, envelope_err, prefixed_err_envelope,
    };
    assert!(check_endpoint("", false).is_ok());
    assert_eq!(
        check_endpoint("s3.amazonaws.com", false).unwrap_err().0,
        "param"
    );
    assert_eq!(
        check_endpoint("ftp://example.com", false).unwrap_err().0,
        "param"
    );
    assert_eq!(check_endpoint("https://", false).unwrap_err().0, "param");
    for host in [
        "http://localhost:9000",
        "http://0.0.0.0",
        "http://[::]",
        "http://127.0.0.1:9000",
        "http://169.254.169.254/latest/meta-data",
        "http://127.1",
        "http://0x7f000001",
        "http://2130706433",
        "http://0177.0.0.1",
        "http://[::1]:9000",
        "http://[fd00:ec2::254]",
    ] {
        assert_eq!(check_endpoint(host, false).unwrap_err().0, "ssrf", "{host}");
    }
    assert!(check_endpoint("http://10.0.0.5:9000", false).is_ok());
    assert_eq!(
        check_endpoint("http://10.0.0.5:9000", true).unwrap_err().0,
        "ssrf"
    );
    assert!(check_endpoint("https://s3.us-east-1.amazonaws.com", true).is_ok());
    assert!(check_endpoint("http://[fd00::1]:9000", true).is_err());

    assert!(envelope_err("OJ_ARG", "bad".into()).contains("OJ_ARG"));
    assert!(prefixed_err_envelope("boom".into()).contains("boom"));
    let (retry, why) = classify_ping_error("connection refused");
    assert!(!retry || !why.is_empty());
    let (retry2, _) = classify_ping_error("timeout");
    assert!(retry2 || !retry);
}

// ---- BlobBackend trait 默认实现（最小化后端，不需 LocalBlob 覆盖） ----

#[tokio::test(flavor = "current_thread")]
async fn blob_backend_default_methods_cover_fallbacks() {
    use super::blob::BlobServed;
    use super::{BlobBackend, BridgeResult};

    struct MinimalBlob(std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>);
    #[async_trait::async_trait]
    impl BlobBackend for MinimalBlob {
        async fn put(&self, key: &str, bytes: &[u8], _ct: Option<&str>) -> BridgeResult<()> {
            self.0
                .lock()
                .unwrap()
                .insert(key.to_string(), bytes.to_vec());
            Ok(())
        }
        async fn get(&self, key: &str) -> BridgeResult<Vec<u8>> {
            self.0
                .lock()
                .unwrap()
                .get(key)
                .cloned()
                .ok_or_else(|| format!("blob not found: {key}").into())
        }
        async fn del(&self, key: &str) -> BridgeResult<()> {
            self.0.lock().unwrap().remove(key);
            Ok(())
        }
        async fn url(&self, key: &str) -> BridgeResult<String> {
            Ok(format!("/blob/{key}"))
        }
        async fn upload_url(&self, _key: &str, _op: &str) -> BridgeResult<serde_json::Value> {
            Err("no presign".into())
        }
        async fn content_type(&self, _key: &str) -> BridgeResult<Option<String>> {
            Ok(Some("text/plain".into()))
        }
        async fn serve(&self, key: &str) -> BridgeResult<BlobServed> {
            Ok(BlobServed::Bytes(self.get(key).await?, None))
        }
    }

    let b = MinimalBlob(Default::default());
    assert!(b.put_stream_open("a", None).await.is_err());
    assert!(b.put_stream_chunk(1, b"x").await.is_err());
    assert!(b.put_stream_finish(1).await.is_err());
    assert!(b.put_stream_abort(1).await.is_err());
    assert_eq!(b.filename("a").await.unwrap(), None);
    assert!(b.put_stream_filename(1, "a.txt").await.is_ok());
    assert!(b.set_filename("a", "a.txt").await.is_ok());
    assert!(!b.multipart_supported());
    assert!(b.buckets().await.is_err());
    assert!(b.bucket_info("b").await.is_err());
    assert!(b.metadata("a").await.is_err());
    assert!(b.versions("a").await.is_err());
    assert!(
        b.url_ex("a", &serde_json::json!({"op": "get"}))
            .await
            .is_err()
    );

    b.put("a", b"0123456789", None).await.unwrap();
    b.copy("a", "a").await.unwrap();
    b.copy("a", "b").await.unwrap();
    assert_eq!(b.get("b").await.unwrap(), b"0123456789");
    b.move_to("b", "b").await.unwrap();
    b.move_to("b", "c").await.unwrap();
    assert_eq!(b.get("c").await.unwrap(), b"0123456789");
    assert!(b.get("b").await.is_err());
    assert_eq!(b.read_range("c", 2, 3).await.unwrap(), b"234");
    assert_eq!(b.read_range("c", 99, 3).await.unwrap(), b"");
    assert_eq!(b.read_range("c", 8, 99).await.unwrap(), b"89");
}

// ---- oj-cert CLI 核心（root crate 依赖，纳入 --lib 覆盖率） ----

#[test]
fn oj_cert_gen_and_renew_roundtrip() {
    let dir = std::env::temp_dir().join(format!("oj-cert-cov-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let now = oj_cert::now_secs();
    let exp = oj_cert::days_to_expiry(now, 1);
    let opts = oj_cert::GenOpts {
        out_dir: dir.clone(),
        bits: 2048,
        nbf: now,
        exp,
    };
    assert!(
        oj_cert::r#gen(&oj_cert::GenOpts {
            exp: now,
            ..opts.clone()
        })
        .is_err(),
        "exp<=nbf 须拒"
    );
    let opts = oj_cert::GenOpts { exp, ..opts };
    let cert = oj_cert::r#gen(&opts).unwrap();
    assert!(cert.exists());
    assert!(dir.join("private.pem").exists());
    assert!(dir.join("public.pem").exists());
    assert!(
        oj_cert::r#gen(&oj_cert::GenOpts { exp, ..opts }).is_err(),
        "禁止覆盖已有私钥"
    );

    let renew = oj_cert::renew(&oj_cert::RenewOpts {
        key_path: dir.join("private.pem"),
        out_dir: Some(dir.join("renewed")),
        nbf: now,
        exp: oj_cert::days_to_expiry(now, 2),
    })
    .unwrap();
    assert!(renew.exists());
    let renew2 = oj_cert::renew(&oj_cert::RenewOpts {
        key_path: dir.join("private.pem"),
        out_dir: None,
        nbf: now,
        exp: oj_cert::days_to_expiry(now, 3),
    })
    .unwrap();
    assert!(renew2.exists());
    assert!(
        oj_cert::renew(&oj_cert::RenewOpts {
            key_path: dir.join("nope.pem"),
            out_dir: None,
            nbf: now,
            exp: now + 1,
        })
        .is_err()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// LocalBlob 流式上传全族（JS putStream* + trait put_stream_filename/abort/墓碑）。
#[tokio::test(flavor = "current_thread")]
async fn blob_put_stream_full_lifecycle_and_error_branches() {
    use super::blob::BlobBackend;

    let fx = BlobFx::new();
    let local = Arc::new(LocalBlob::new(&fx.root, "http://localhost:9778").unwrap());
    let bridge = Bridge::with_dbs_and_loader(
        Default::default(),
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
        None,
        Extras {
            blobs: Some(registry_with_default(local.clone())),
            ..Default::default()
        },
    );
    async fn run(bridge: &Bridge, src: &str) -> Value {
        let pool = RuntimePool::new(bridge.stable(), false, Arc::new(KillSwitch::default()));
        let mut rt = pool.checkout().await.unwrap();
        run_to_completion(&mut rt, "blob_stream.js", src.to_string())
            .await
            .unwrap();
        let state = super::runtime::op_state(&rt);
        let g = state.borrow();
        serde_json::from_slice(&g.borrow::<ReqState>().response.clone().unwrap()).unwrap()
    }

    let v = run(
        &bridge,
        r#"(async () => {
          const id = await blob.putStreamOpen("nested/dir/stream.txt", "text/plain");
          await blob.putStreamChunk(id, new TextEncoder().encode("hello "));
          await blob.putStreamChunk(id, new TextEncoder().encode("world"));
          await blob.putStreamFinish(id);
          const data = new TextDecoder().decode(await blob.get("nested/dir/stream.txt"));
          let finishAgain = null, abortAfterFinish = null, chunkClosed = null;
          try { await blob.putStreamFinish(id); } catch (e) { finishAgain = e.message; }
          try { await blob.putStreamAbort(id); } catch (e) { abortAfterFinish = e.message; }
          try { await blob.putStreamChunk(id, new TextEncoder().encode("x")); } catch (e) { chunkClosed = e.message; }
          const id2 = await blob.putStreamOpen("abort.txt");
          await blob.putStreamChunk(id2, new TextEncoder().encode("partial"));
          await blob.putStreamAbort(id2);
          let getAborted = null;
          try { await blob.get("abort.txt"); } catch (e) { getAborted = e.message; }
          let badKey = null;
          try { await blob.putStreamOpen("../escape.txt"); } catch (e) { badKey = e.message; }
          let unknown = null;
          try { await blob.putStreamChunk(999999n, new TextEncoder().encode("x")); } catch (e) { unknown = e.message; }
          json.ok({ data, finishAgain, abortAfterFinish, chunkClosed, getAborted, badKey, unknown });
        })();"#,
    )
    .await;
    assert_eq!(v["code"], json!(0), "{v}");
    assert_eq!(v["data"]["data"], json!("hello world"));
    assert!(
        v["data"]["finishAgain"]
            .as_str()
            .unwrap()
            .contains("already closed")
    );
    assert!(
        v["data"]["abortAfterFinish"]
            .as_str()
            .unwrap()
            .contains("already finished")
    );
    assert!(
        v["data"]["chunkClosed"]
            .as_str()
            .unwrap()
            .contains("already closed")
    );
    assert!(v["data"]["getAborted"].is_string());
    assert!(v["data"]["badKey"].is_string());
    assert!(
        v["data"]["unknown"]
            .as_str()
            .unwrap()
            .contains("unknown upload")
    );

    // trait 层文件名 + ct sidecar + 双 finish/abort 错误。
    let id = local
        .put_stream_open("with-name.bin", Some("application/octet-stream"))
        .await
        .unwrap();
    local.put_stream_filename(id, "original.bin").await.unwrap();
    local.put_stream_chunk(id, b"payload").await.unwrap();
    local.put_stream_finish(id).await.unwrap();
    assert!(
        local
            .get("with-name.bin")
            .await
            .unwrap()
            .starts_with(b"payload")
    );
    assert!(!local.metadata("with-name.bin").await.unwrap().is_null());
    assert_eq!(
        std::fs::read_to_string(fx.root.join("with-name.bin.filename")).unwrap(),
        "original.bin"
    );
    assert!(local.put_stream_filename(id, "x").await.is_ok());
    assert!(local.put_stream_abort(id).await.is_err());
    assert!(local.put_stream_chunk(8888, b"x").await.is_err());
    assert!(local.put_stream_finish(8888).await.is_err());
    assert!(local.put_stream_abort(8888).await.is_ok()); // 未知 id 幂等成功
    // 8MiB chunk 上限（不触碰后端）。
    let big = run(
        &bridge,
        r#"(async () => {
          const id = await blob.putStreamOpen("big.bin");
          let err = null;
          try { await blob.putStreamChunk(id, new Uint8Array(8 * 1024 * 1024 + 1)); }
          catch (e) { err = e.message; }
          await blob.putStreamAbort(id);
          json.ok({ err });
        })();"#,
    )
    .await;
    assert_eq!(big["code"], json!(0), "{big}");
    assert!(big["data"]["err"].as_str().unwrap().contains("8MiB limit"));
}

/// blob.register / ping / unregister / 动态路由全分支（fake DynamicBlobFactory，零网络）。
#[tokio::test(flavor = "current_thread")]
async fn blob_dynamic_register_ping_and_error_taxonomy() {
    use super::blob::BlobServed;
    use super::blob_dynamic::{BlobDynamicCfg, BlobDynamicRegistry, DynamicBlobFactory};
    use super::{BlobBackend, BridgeResult};

    struct PingBlob(String); // 存 ping 错误前缀
    #[async_trait::async_trait]
    impl BlobBackend for PingBlob {
        async fn put(&self, _: &str, _: &[u8], _: Option<&str>) -> BridgeResult<()> {
            Ok(())
        }
        async fn get(&self, _: &str) -> BridgeResult<Vec<u8>> {
            Err(format!("{}something", self.0).into())
        }
        async fn del(&self, _: &str) -> BridgeResult<()> {
            Ok(())
        }
        async fn url(&self, _: &str) -> BridgeResult<String> {
            Ok("http://x".into())
        }
        async fn upload_url(&self, _: &str, _: &str) -> BridgeResult<serde_json::Value> {
            Ok(json!({}))
        }
        async fn content_type(&self, _: &str) -> BridgeResult<Option<String>> {
            Ok(None)
        }
        async fn serve(&self, key: &str) -> BridgeResult<BlobServed> {
            Ok(BlobServed::Bytes(self.get(key).await?, None))
        }
    }
    struct FakeFactory;
    #[async_trait::async_trait]
    impl DynamicBlobFactory for FakeFactory {
        async fn connect(&self, _: &str, cfg_json: &str) -> BridgeResult<Arc<dyn BlobBackend>> {
            let cfg: Value = serde_json::from_str(cfg_json).unwrap();
            let key = cfg["access_key"].as_str().unwrap_or("");
            if key == "__connect_err" {
                return Err("fake connect failed".into());
            }
            Ok(Arc::new(PingBlob(key.to_string())))
        }
    }
    let dyn_reg = Arc::new(BlobDynamicRegistry::new(
        Some(Arc::new(FakeFactory)),
        BlobDynamicCfg::from_section(true, 2, false),
    ));
    let local = Arc::new(
        LocalBlob::new(
            &std::env::temp_dir().join(format!(
                "oj-blob-dyn-{}",
                SEQ.fetch_add(1, Ordering::SeqCst)
            )),
            "http://localhost:9778",
        )
        .unwrap(),
    );
    let bridge = Bridge::with_dbs_and_loader(
        Default::default(),
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
        None,
        Extras {
            blobs: Some(registry_with_default(local)),
            blob_dynamic: Some(dyn_reg),
            ..Default::default()
        },
    );
    let pool = RuntimePool::new(bridge.stable(), false, Arc::new(KillSwitch::default()));
    let mut rt = pool.checkout().await.unwrap();
    run_to_completion(
        &mut rt,
        "blob_dyn.js",
        r#"(async () => {
          const errs = {};
          const reg = (name, cfg) => blob.register(name, cfg);
          const steps = {
            badJson: () => reg("d1", "{bad"),
            badDriver: () => reg("d1", {driver:"gcs", bucket:"b"}),
            ssrf: () => reg("d1", {driver:"s3", bucket:"b", endpoint:"http://127.0.0.1:9000"}),
            missingBucket: () => reg("d1", {driver:"s3", endpoint:""}),
            badSecretRef: () => reg("d1", {driver:"s3", bucket:"b", credentials:{secretRef:"ENC[missing]"}}),
            connectErr: () => reg("d1", {driver:"s3", bucket:"b", credentials:{accessKey:"__connect_err"}}),
          };
          for (const [k, fn] of Object.entries(steps)) {
            try { await fn(); errs[k] = "OK"; } catch (e) { errs[k] = String(e.message); }
          }
          const ok = await reg("dyn-ok", {driver:"s3", bucket:"b", endpoint:"https://s3.example.com",
            region:"us-east-1", pathStyle:true, credentials:{accessKey:"blob:notfound:", secretKey:"s"}});
          const listed = await blob.listRegistered();
          const ping1 = await blob.ping("dyn-ok");
          let got = null;
          try { await blob("dyn-ok").get("object"); } catch (e) { got = String(e.message); }
          const bad = await reg("dyn-bad", {driver:"s3", bucket:"b", credentials:{accessKey:"blob:nobucket:"}});
          const ping2 = await blob.ping("dyn-bad");
          const un = await blob.unregister("dyn-bad");
          let gone = "OK";
          try { await blob.ping("dyn-bad"); } catch (e) { gone = String(e.message); }
          json.ok({errs, ok, listed, ping1, got, ping2, un, gone});
        })();"#.to_string(),
    ).await.unwrap();
    let v: Value = {
        let state = super::runtime::op_state(&rt);
        let g = state.borrow();
        serde_json::from_slice(&g.borrow::<ReqState>().response.clone().unwrap()).unwrap()
    };
    assert_eq!(v["code"], 0, "{v}");
    let d = &v["data"];
    for k in [
        "badJson",
        "badDriver",
        "ssrf",
        "missingBucket",
        "badSecretRef",
        "connectErr",
    ] {
        assert_ne!(d["errs"][k], json!("OK"), "{k} should reject");
    }
    assert_eq!(d["listed"][0]["name"], json!("dyn-ok"), "{v}");
    assert_eq!(d["ping1"]["ok"], json!(true));
    assert_eq!(d["ping2"]["ok"], json!(false));
    assert!(d["un"].is_null());
    assert!(d["gone"].as_str().unwrap().contains("not registered"));
}

/// multipart 五态 + uploadLimits + uploadPartUrl 参数校验（fake upload_url 回显协议 JSON）。
#[tokio::test(flavor = "current_thread")]
async fn blob_multipart_five_states_and_limits() {
    use super::blob::{BlobRegistry, BlobServed};
    use super::{BlobBackend, BridgeResult};

    struct MultipartStub(String); // mode: ok / nonobj / err
    #[async_trait::async_trait]
    impl BlobBackend for MultipartStub {
        async fn put(&self, _: &str, _: &[u8], _: Option<&str>) -> BridgeResult<()> {
            Ok(())
        }
        async fn get(&self, _: &str) -> BridgeResult<Vec<u8>> {
            Ok(vec![])
        }
        async fn del(&self, _: &str) -> BridgeResult<()> {
            Ok(())
        }
        async fn url(&self, _: &str) -> BridgeResult<String> {
            Ok("http://x".into())
        }
        async fn upload_url(&self, _: &str, op: &str) -> BridgeResult<serde_json::Value> {
            match self.0.as_str() {
                "err" => Err("fake multipart backend failure".into()),
                "nonobj" => Ok(serde_json::Value::String("not-an-object".into())),
                _ => {
                    let mut v: Value = serde_json::from_str(op).unwrap();
                    v["echo"] = json!(true);
                    v["url"] = json!("https://example.com/presigned");
                    v["parts"] = json!([{"partNumber": 1, "size": 10, "etag": "e1"}]);
                    Ok(v)
                }
            }
        }
        async fn content_type(&self, _: &str) -> BridgeResult<Option<String>> {
            Ok(None)
        }
        fn multipart_supported(&self) -> bool {
            true
        }
        async fn serve(&self, key: &str) -> BridgeResult<BlobServed> {
            Ok(BlobServed::Bytes(self.get(key).await?, None))
        }
    }

    let mut reg = BlobRegistry::new();
    reg.register("mp", Arc::new(MultipartStub("ok".into())))
        .unwrap();
    reg.register("mp-err", Arc::new(MultipartStub("err".into())))
        .unwrap();
    reg.register("mp-nonobj", Arc::new(MultipartStub("nonobj".into())))
        .unwrap();
    let local = Arc::new(
        LocalBlob::new(
            &std::env::temp_dir()
                .join(format!("oj-blob-mp-{}", SEQ.fetch_add(1, Ordering::SeqCst))),
            "http://localhost:9778",
        )
        .unwrap(),
    );
    reg.register("default", local).unwrap();
    let bridge = Bridge::with_dbs_and_loader(
        Default::default(),
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
        None,
        Extras {
            blobs: Some(Arc::new(reg)),
            ..Default::default()
        },
    );
    let pool = RuntimePool::new(bridge.stable(), false, Arc::new(KillSwitch::default()));
    let mut rt = pool.checkout().await.unwrap();
    let src = r#"(async () => {
      const mp = blob("mp");
      const url0 = await mp.uploadUrl("k", {kind:"multipart"});
      const part = await mp.uploadPartUrl("k", "u1", 3);
      const parts = await mp.multipartParts("k", "u1");
      await mp.multipartComplete("k", "u1", [{partNumber: 2, etag: "e2"}, {part_number: 1, etag: "e1"}]);
      await mp.multipartAbort("k", "u1");
      const limits = await mp.uploadLimits();
      const localLimits = await blob("default").uploadLimits();
      const errs = {};
      const tryIt = async (name, fn) => {
        try { const v = await fn(); errs[name] = {ok: true, v}; }
        catch (e) { errs[name] = {ok: false, msg: String(e.message ?? e)}; }
      };
      await tryIt("partZero", () => mp.uploadPartUrl("k", "u1", 0));
      await tryIt("partOver", () => mp.uploadPartUrl("k", "u1", 10001));
      await tryIt("partNan", () => mp.uploadPartUrl("k", "u1", NaN));
      await tryIt("badParts", () => Deno.core.ops.op_blob_multipart_complete("mp", "k", "u1", "{bad"));
      await tryIt("errBackend", () => blob("mp-err").multipartParts("k", "u1"));
      const nonobj = await Deno.core.ops.op_blob_multipart_parts("mp-nonobj", "k", "u1");
      json.ok({url0, part, parts, limits, localLimits, errs, nonobj});
    })();"#;
    run_to_completion(&mut rt, "blob_mp.js", src.to_string())
        .await
        .unwrap();
    let v: Value = {
        let state = super::runtime::op_state(&rt);
        let g = state.borrow();
        serde_json::from_slice(&g.borrow::<ReqState>().response.clone().unwrap()).unwrap()
    };
    assert_eq!(v["code"], 0, "{v}");
    let d = &v["data"];
    assert_eq!(
        serde_json::from_str::<Value>(d["url0"].as_str().unwrap()).unwrap()["echo"],
        true
    );
    assert_eq!(d["part"], "https://example.com/presigned");
    assert_eq!(
        d["parts"],
        json!([{"partNumber": 1, "size": 10, "etag": "e1"}])
    );
    assert_eq!(d["limits"]["multipartSupported"], true);
    assert_eq!(d["localLimits"]["multipartSupported"], false);
    assert!(
        d["errs"]["partZero"]["msg"]
            .as_str()
            .unwrap()
            .contains("1..=10000"),
        "errs={}",
        d["errs"]
    );
    assert!(
        d["errs"]["partOver"]["msg"]
            .as_str()
            .unwrap()
            .contains("1..=10000")
    );
    assert!(
        d["errs"]["partNan"]["msg"]
            .as_str()
            .unwrap()
            .contains("partNumber")
    );
    assert!(
        d["errs"]["badParts"]["msg"]
            .as_str()
            .unwrap_or("")
            .contains("bad parts JSON"),
        "badParts={}",
        d["errs"]["badParts"]
    );
    assert!(
        d["errs"]["errBackend"]["msg"]
            .as_str()
            .unwrap()
            .contains("backend failure")
    );
    assert_eq!(
        serde_json::from_str::<Value>(d["nonobj"].as_str().unwrap()).unwrap(),
        json!({"ok": true})
    );
}
