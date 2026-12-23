//! blob_meta op 层与 walk_local/decode_token 补盲：fake BlobBackend 覆盖 7 个 op
//! 的成功、参数校验、not_supported 后端错误与 urlCapabilities 保守回落分支。

use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};

use super::blob::{BlobBackend, BlobRegistry, BlobServed};
use super::blob_meta::{
    Cursor, ListOpts, ListPage, RawNext, decode_token, encode_token, walk_local,
};
use super::runtime::{KillSwitch, RuntimePool, run_to_completion};
use super::{Bridge, BridgeResult, Extras, InMemoryKV, ReqState, SchemaRegistry};

struct FullMeta;
#[async_trait::async_trait]
impl BlobBackend for FullMeta {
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
        Ok("https://cdn.example/signed".into())
    }
    async fn upload_url(&self, _: &str, _: &str) -> BridgeResult<Value> {
        Ok(json!({}))
    }
    async fn content_type(&self, _: &str) -> BridgeResult<Option<String>> {
        Ok(None)
    }
    async fn serve(&self, _: &str) -> BridgeResult<BlobServed> {
        Ok(BlobServed::Bytes(vec![], None))
    }

    async fn list(&self, opts: &ListOpts) -> BridgeResult<ListPage> {
        Ok(ListPage {
            objects: vec![json!({"key": "a.txt", "size": 3})],
            prefixes: vec!["dir/".into()],
            raw_next: if opts.max_keys == 11 {
                Some(RawNext::Local {
                    after: ('o', "a.txt".into()),
                })
            } else {
                Some(RawNext::S3 {
                    token: "s3-next".into(),
                })
            },
            is_truncated: opts.max_keys != 13,
        })
    }
    async fn buckets(&self) -> BridgeResult<Value> {
        Ok(json!({"buckets": [{"name": "b1"}]}))
    }
    async fn bucket_info(&self, bucket: &str) -> BridgeResult<Value> {
        Ok(json!({"versioning": "Enabled", "name": bucket}))
    }
    async fn metadata(&self, key: &str) -> BridgeResult<Value> {
        Ok(json!({"key": key, "contentLength": 3}))
    }
    async fn versions(&self, _: &str) -> BridgeResult<Value> {
        Ok(json!({"versions": [{"versionId": "v1"}]}))
    }
    async fn url_ex(&self, key: &str, op: &Value) -> BridgeResult<Value> {
        if op["kind"] == "caps" {
            return Ok(
                json!({"maxTtlSeconds": 604800, "supportsDisposition": true, "returnsUnauthenticatedLink": false}),
            );
        }
        Ok(json!({"url": format!("https://signed/{key}?opts=1")}))
    }
}

struct BareBlob;
#[async_trait::async_trait]
impl BlobBackend for BareBlob {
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
        Ok("http://local/u".into())
    }
    async fn upload_url(&self, _: &str, _: &str) -> BridgeResult<Value> {
        Ok(json!({}))
    }
    async fn content_type(&self, _: &str) -> BridgeResult<Option<String>> {
        Ok(None)
    }
    async fn serve(&self, _: &str) -> BridgeResult<BlobServed> {
        Ok(BlobServed::Bytes(vec![], None))
    }
    // url_ex 对 caps 也报错 → 触发 urlCapabilities 保守回落；其余 url_ex Err → prefixed_err_envelope
    async fn url_ex(&self, _: &str, _: &Value) -> BridgeResult<Value> {
        Err("blob:not_supported: url_ex unsupported".into())
    }
}

#[tokio::test(flavor = "current_thread")]
async fn blob_meta_ops_cover_success_validation_and_backend_errors() {
    let mut reg = BlobRegistry::new();
    reg.register("m", Arc::new(FullMeta)).unwrap();
    reg.register("bare", Arc::new(BareBlob)).unwrap();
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
    {
        let state = super::runtime::op_state(&rt);
        state.borrow_mut().borrow_mut::<ReqState>().req.tenant_id = Some("t-1".into());
    }
    // 预构造若干 token（覆盖 decode_token 各错误臂与 S3/Local 游标）
    let b64 = |v: Value| {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(v.to_string())
    };
    let cross_tenant = b64(json!({"v":1,"tenant":"other","name":"m","after":null}));
    let cross_name = b64(json!({"v":1,"tenant":"t-1","name":"other","after":null}));
    let bad_kind = b64(json!({"v":1,"tenant":"t-1","name":"m","after":{"kind":"x","key":"k"}}));
    let empty_key = b64(json!({"v":1,"tenant":"t-1","name":"m","after":{"kind":"o","key":""}}));
    let s3_tok = b64(json!({"v":1,"tenant":"t-1","name":"m","s3":"s3cur"}));
    let null_after = b64(json!({"v":1,"tenant":"t-1","name":"m","after":null}));
    let not_json = {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(b"not json{")
    };

    let src = format!(
        r#"(async () => {{
      const ops = Deno.core.ops;
      const P = (s) => JSON.parse(s);
      const listDefault = P(await ops.op_blob_list("m", null));
      const listL = P(await ops.op_blob_list("m", JSON.stringify({{maxKeys: 11}})));
      const listS3 = P(await ops.op_blob_list("m", JSON.stringify({{maxKeys: 12}})));
      const listNotTrunc = P(await ops.op_blob_list("m", JSON.stringify({{maxKeys: 13}})));
      const listS3Follow = P(await ops.op_blob_list("m", JSON.stringify({{token: "{s3_tok}"}})));
      const listNullAfter = P(await ops.op_blob_list("m", JSON.stringify({{token: "{null_after}"}})));
      const listContName = P(await ops.op_blob_list("m", JSON.stringify({{continuationToken: "{null_after}"}})));
      const listBadJsonOpt = await ops.op_blob_list("m", "{{bad").catch(e => String(e.message ?? e));
      const listBadTokB64 = P(await ops.op_blob_list("m", JSON.stringify({{token: "!!!notb64"}})));
      const listBadTokJson = P(await ops.op_blob_list("m", JSON.stringify({{token: "{not_json}"}})));
      const listCrossT = P(await ops.op_blob_list("m", JSON.stringify({{token: "{cross_tenant}"}})));
      const listCrossN = P(await ops.op_blob_list("m", JSON.stringify({{token: "{cross_name}"}})));
      const listBadKind = P(await ops.op_blob_list("m", JSON.stringify({{token: "{bad_kind}"}})));
      const listEmptyKey = P(await ops.op_blob_list("m", JSON.stringify({{token: "{empty_key}"}})));
      const listBucketOpt = P(await ops.op_blob_list("m", JSON.stringify({{bucket: "b"}})));
      const listMaxFrac = P(await ops.op_blob_list("m", JSON.stringify({{maxKeys: 1.5}})));
      const listMaxZero = P(await ops.op_blob_list("m", JSON.stringify({{maxKeys: 0}})));
      const listMaxOver = P(await ops.op_blob_list("m", JSON.stringify({{maxKeys: 1001}})));
      const listMaxStr = P(await ops.op_blob_list("m", JSON.stringify({{maxKeys: "x"}})));
      const listBare = P(await ops.op_blob_list("bare", null));
      const bucketsOk = P(await ops.op_blob_buckets("m"));
      const bucketsBare = P(await ops.op_blob_buckets("bare"));
      const biEmpty = P(await ops.op_blob_bucket_info("", "m"));
      const biOk = P(await ops.op_blob_bucket_info("b1", "m"));
      const biBare = P(await ops.op_blob_bucket_info("b1", "bare"));
      const mdBadKey = P(await ops.op_blob_metadata("../x", "m"));
      const mdOk = P(await ops.op_blob_metadata("a.txt", "m"));
      const mdBare = P(await ops.op_blob_metadata("a.txt", "bare"));
      const vBadKey = P(await ops.op_blob_versions("../x", "m"));
      const vOk = P(await ops.op_blob_versions("a.txt", "m"));
      const vBare = P(await ops.op_blob_versions("a.txt", "bare"));
      const urlBadKey = P(await ops.op_blob_url_ex("m", "../x", null));
      const urlLegacy = P(await ops.op_blob_url_ex("m", "a.txt", null));
      const urlEmptyStr = P(await ops.op_blob_url_ex("m", "a.txt", ""));
      const urlExOk = P(await ops.op_blob_url_ex("m", "a.txt", JSON.stringify({{expiresIn: 120, disposition: "attachment", fileName: "a.txt"}})));
      const urlBareLegacy = P(await ops.op_blob_url_ex("bare", "a.txt", null));
      const urlBareEx = P(await ops.op_blob_url_ex("bare", "a.txt", JSON.stringify({{expiresIn: 120}})));
      const uBadJson = await ops.op_blob_url_ex("m", "a.txt", "{{bad").catch(e => String(e.message ?? e));
      const uExpStr = P(await ops.op_blob_url_ex("m", "a.txt", JSON.stringify({{expiresIn: "abc"}})));
      const uExpFrac = P(await ops.op_blob_url_ex("m", "a.txt", JSON.stringify({{expiresIn: 60.5}})));
      const uExpLow = P(await ops.op_blob_url_ex("m", "a.txt", JSON.stringify({{expiresIn: 10}})));
      const uDispBad = P(await ops.op_blob_url_ex("m", "a.txt", JSON.stringify({{disposition: "weird"}})));
      const uDispNoFile = P(await ops.op_blob_url_ex("m", "a.txt", JSON.stringify({{disposition: "inline"}})));
      const uDispInlineNoFile = P(await ops.op_blob_url_ex("m", "a.txt", JSON.stringify({{disposition: "inline", fileName: ""}})));
      const uDispAttachmentOk = P(await ops.op_blob_url_ex("m", "a.txt", JSON.stringify({{disposition: "attachment", fileName: "f"}})));
      const capsOk = P(await ops.op_blob_url_capabilities("m"));
      const capsFallback = P(await ops.op_blob_url_capabilities("bare"));
      return json.ok({{listDefault, listL, listS3, listNotTrunc, listS3Follow, listNullAfter, listContName,
        listBadJsonOpt, listBadTokB64, listBadTokJson, listCrossT, listCrossN, listBadKind, listEmptyKey,
        listBucketOpt, listMaxFrac, listMaxZero, listMaxOver, listMaxStr, listBare,
        bucketsOk, bucketsBare, biEmpty, biOk, biBare, mdBadKey, mdOk, mdBare, vBadKey, vOk, vBare,
        urlBadKey, urlLegacy, urlEmptyStr, urlExOk, urlBareLegacy, urlBareEx, uBadJson, uExpStr, uExpFrac,
        uExpLow, uDispBad, uDispNoFile, uDispInlineNoFile, uDispAttachmentOk, capsOk, capsFallback}});
    }})();"#
    );
    run_to_completion(&mut rt, "blob_meta_ops.js", src)
        .await
        .unwrap();
    let v: Value = {
        let state = super::runtime::op_state(&rt);
        let g = state.borrow();
        serde_json::from_slice(&g.borrow::<ReqState>().response.clone().unwrap()).unwrap()
    };
    assert_eq!(v["code"], 0, "{v}");
    let d = &v["data"];
    assert_eq!(d["listDefault"]["ok"], true);
    assert!(
        d["listNotTrunc"].get("nextContinuationToken").is_none(),
        "isTruncated=false 时不出 token"
    );
    assert!(d["listL"]["nextContinuationToken"].is_string());
    assert!(d["listS3"]["nextContinuationToken"].is_string());
    for k in [
        "listS3Follow",
        "listNullAfter",
        "listContName",
        "bucketsOk",
        "biOk",
        "mdOk",
        "vOk",
        "urlLegacy",
        "urlEmptyStr",
        "urlExOk",
        "uDispAttachmentOk",
        "capsOk",
    ] {
        assert_eq!(d[k]["ok"], true, "{k}: {d}");
    }
    for k in [
        "listBadTokB64",
        "listBadTokJson",
        "listCrossT",
        "listCrossN",
        "listBadKind",
        "listEmptyKey",
        "listBucketOpt",
        "listMaxFrac",
        "listMaxZero",
        "listMaxOver",
        "listMaxStr",
        "listBare",
        "bucketsBare",
        "biEmpty",
        "biBare",
        "mdBadKey",
        "mdBare",
        "vBadKey",
        "vBare",
        "urlBadKey",
        "urlBareEx",
        "uExpStr",
        "uExpFrac",
        "uExpLow",
        "uDispBad",
        "uDispNoFile",
        "uDispInlineNoFile",
    ] {
        assert_eq!(d[k]["ok"], false, "{k} should be err: {}", d[k]);
    }
    assert_eq!(d["capsFallback"]["maxTtlSeconds"], 0);
    assert!(
        d["listBadJsonOpt"]
            .as_str()
            .unwrap()
            .contains("bad opts JSON"),
        "{}",
        d["listBadJsonOpt"]
    );
    assert!(d["uBadJson"].as_str().unwrap().contains("bad opts JSON"));
    assert_eq!(d["listDefault"]["ok"], true);
}

#[test]
fn walk_local_cursor_prefix_fold_and_sidecar_branches() {
    let dir = std::env::temp_dir().join(format!(
        "oj-bmeta-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("a.txt"), b"aaa").unwrap();
    std::fs::write(dir.join("a.txt.ct"), b"text/plain").unwrap(); // sidecar 过滤
    std::fs::write(dir.join(".oj-tmp-upload-xyz"), b"tmp").unwrap(); // 临时上传过滤
    std::fs::write(dir.join("sub").join("b.txt"), b"bbb").unwrap();
    std::fs::write(dir.join("sub").join("orphan.ct"), b"orphan").unwrap(); // 无对应主文件，不过滤

    let opts = ListOpts {
        prefix: String::new(),
        delimiter: "/".into(),
        max_keys: 10,
        cursor: None,
        include_versions: false,
    };
    let (out, prefixes, trunc) = walk_local(Path::new(&dir), &opts, None).unwrap();
    assert!(!trunc);
    assert!(
        out.iter()
            .all(|e| e.key != "a.txt.ct" && !e.key.starts_with(".oj-tmp"))
    );
    assert!(
        prefixes.contains(&"sub/".to_string()),
        "fold 目录出 prefix: {prefixes:?}"
    );

    // 非 fold 递归进入子目录 + 孤儿 .ct 不被过滤
    let opts2 = ListOpts {
        delimiter: String::new(),
        ..opts.clone()
    };
    let (out2, _, _) = walk_local(Path::new(&dir), &opts2, None).unwrap();
    assert!(out2.iter().any(|e| e.key == "sub/b.txt"));
    assert!(out2.iter().any(|e| e.key == "sub/orphan.ct"));

    // after 游标跳过 Less 与 Equal（同 key 比较 e.kind <= ak）
    let after_p = Some(('p', "sub/".to_string()));
    let (out3, prefixes3, _) = walk_local(Path::new(&dir), &opts2, after_p).unwrap();
    assert!(out3.iter().all(|e| e.key.as_str() > "sub/") && prefixes3.is_empty());

    // prefix 落在文件级（非目录边界）→ byte_prefix 字面量过滤
    let opts3 = ListOpts {
        prefix: "sub/b".into(),
        delimiter: String::new(),
        ..opts2.clone()
    };
    let (out4, _, _) = walk_local(Path::new(&dir), &opts3, None).unwrap();
    assert!(
        out4.iter().all(|e| e.key.starts_with("sub/b")),
        "{:?}",
        out4.iter().map(|e| e.key.as_str()).collect::<Vec<_>>()
    );

    // 预算截断：budget=0 触发 emit_entry 的 *budget == 0 臂（需要预算先耗尽后还有后续项）
    let opts4 = ListOpts {
        max_keys: 1,
        delimiter: String::new(),
        ..opts2.clone()
    };
    let (_, _, trunc2) = walk_local(Path::new(&dir), &opts4, None).unwrap();
    assert!(trunc2);
    let tok = encode_token(
        None,
        "m",
        &Cursor::S3 {
            token: "tok9".into(),
        },
    );
    assert!(
        matches!(decode_token(None, "m", &tok).unwrap(), Cursor::S3 { token } if token == "tok9")
    );
    let tok2 = encode_token(None, "m", &Cursor::Local { after: None });
    assert!(matches!(
        decode_token(None, "m", &tok2).unwrap(),
        Cursor::Local { after: None }
    ));
    let _ = std::fs::remove_dir_all(&dir);
}
