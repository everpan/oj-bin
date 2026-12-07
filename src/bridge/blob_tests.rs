#[test]
fn blob_registry_multi_backend_and_duplicate_fails() {
    let root = std::env::temp_dir().join(format!("oj-blobreg-{}", std::process::id()));
    let mk = || Arc::new(LocalBlob::new(&root, "/v1/api").unwrap()) as Arc<dyn BlobBackend>;
    let mut r = BlobRegistry::new();
    assert!(r.default().is_none());
    r.register("default", mk()).unwrap();
    r.register("img", mk()).unwrap();
    assert!(r.default().is_some());
    assert!(r.get("img").is_some());
    assert_eq!(r.names(), vec!["default".to_string(), "img".to_string()]);
    // 重名 fail fast
    assert!(r.register("img", mk()).is_err());
    let _ = std::fs::remove_dir_all(&root);
}

use super::*;

use serde_json::Value;

use crate::bridge::{BlobServed, Bridge, Extras, InMemoryKV, RequestInfo, SchemaRegistry};
// S3 配置测试随 S3Blob 迁插件（oj-blob-s3，Task 4.2）；core 不再引用 BlobCfg。

fn tmp_root() -> std::path::PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let d = std::env::temp_dir().join(format!(
        "oj-blob-{}-{}",
        std::process::id(),
        N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[tokio::test(flavor = "current_thread")]
async fn local_roundtrip_and_traversal_rejected() {
    let root = tmp_root();
    let b = LocalBlob::new(&root, "/v1/api").unwrap();
    b.put("a/b.png", b"PNGDATA", Some("image/png"))
        .await
        .unwrap();
    assert_eq!(b.get("a/b.png").await.unwrap(), b"PNGDATA".to_vec());
    assert_eq!(b.url("a/b.png").await.unwrap(), "/v1/api/blob/a/b.png");
    assert_eq!(
        b.content_type("a/b.png").await.unwrap().as_deref(),
        Some("image/png")
    );
    // 显式非常规 ct 走 sidecar；无 ct 回落扩展名推断
    b.put("x.bin", b"B", Some("application/x-foo"))
        .await
        .unwrap();
    assert_eq!(
        b.content_type("x.bin").await.unwrap().as_deref(),
        Some("application/x-foo")
    );
    b.put("y.png", b"P", None).await.unwrap();
    assert_eq!(
        b.content_type("y.png").await.unwrap().as_deref(),
        Some("image/png")
    );
    b.del("a/b.png").await.unwrap();
    assert!(b.get("a/b.png").await.is_err());
    for bad in ["../x", "a/../b", "", "/abs", "a//b", "a\\b"] {
        assert!(!valid_key(bad), "{bad}");
        assert!(b.put(bad, b"x", None).await.is_err(), "{bad}");
    }
}

#[test]
fn infer_content_type_by_extension() {
    assert_eq!(infer_content_type("a.png"), Some("image/png".into()));
    assert_eq!(infer_content_type("a.JPG"), Some("image/jpeg".into()));
    assert_eq!(infer_content_type("a.svg"), Some("image/svg+xml".into()));
    assert_eq!(infer_content_type("a.pdf"), Some("application/pdf".into()));
    assert_eq!(
        infer_content_type("a.json"),
        Some("application/json".into())
    );
    assert_eq!(infer_content_type("a.mp4"), Some("video/mp4".into()));
    assert_eq!(infer_content_type("a.unknown"), None);
}

/// 非 default local 后端 url() 明确报错（下载路由仅服务 default，spec §2 裁决）。
#[tokio::test(flavor = "current_thread")]
async fn local_blob_url_errors_when_not_default() {
    let root = tmp_root();
    let b = LocalBlob::named("img", &root, "/v1/api").unwrap();
    let e = b
        .url("k")
        .await
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(
        e.contains("only available for the 'default' backend"),
        "{e}"
    );
    // default 名不受影响
    let d = LocalBlob::new(&root, "/v1/api").unwrap();
    assert_eq!(d.url("k").await.unwrap(), "/v1/api/blob/k");
}

/// blob(name) 工厂：命名分发 + default 兼容旧调用 + 未配置名首次调用期报错（spec §2）。
#[tokio::test(flavor = "current_thread")]
async fn blob_named_factory_dispatch() {
    let root_d = tmp_root();
    let root_i = tmp_root();
    let mut reg = BlobRegistry::new();
    reg.register(
        "default",
        Arc::new(LocalBlob::new(&root_d, "/v1/api").unwrap()),
    )
    .unwrap();
    reg.register("img", Arc::new(LocalBlob::new(&root_i, "/v1/api").unwrap()))
        .unwrap();
    let b = Bridge::with_dbs_and_loader(
        std::collections::HashMap::new(),
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
        None,
        Extras {
            blobs: Some(Arc::new(reg)),
            ..Default::default()
        },
    );
    // 命名分发：img 与 default 互不串（同名 key 不同内容）
    let cap = b
        .run_with(
            r#"
                (async () => {
                    await blob("img").put("k.txt", new Uint8Array([73, 77, 71]), "text/plain");
                    await blob.put("k.txt", new Uint8Array([68, 69, 70]), "text/plain");
                    const img = Array.from(await blob("img").get("k.txt")).join(",");
                    const def = Array.from(await blob.get("k.txt")).join(",");
                    json.ok({ img, def });
                })().catch((e) => json.fail(500, String(e)));
                "#,
            RequestInfo::default(),
        )
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&cap.body).unwrap();
    assert_eq!(v["code"], 0, "{v}");
    assert_eq!(v["data"]["img"], "73,77,71", "{v}");
    assert_eq!(v["data"]["def"], "68,69,70", "{v}");
    assert!(root_i.join("k.txt").is_file() && root_d.join("k.txt").is_file());
    // 未配置名：首次调用期报错（name 入文案）
    let cap = b
            .run_with(
                r#"(async () => { await blob("ghost").get("k"); json.ok({}); })().catch((e) => json.ok({ err: String(e) }));"#,
                RequestInfo::default(),
            )
            .await
            .unwrap();
    let v: Value = serde_json::from_slice(&cap.body).unwrap();
    assert!(
        v["data"]["err"]
            .as_str()
            .unwrap()
            .contains("blob backend 'ghost' not configured"),
        "{v}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn put_stream_filename_sidecar_roundtrips_for_disposition() {
    let root = tmp_root();
    let b = LocalBlob::new(&root, "/v1/api").unwrap();
    // 无原名：filename 查询 None
    let id = b
        .put_stream_open("export/a.csv", Some("text/csv"))
        .await
        .unwrap();
    b.put_stream_chunk(id, b"x").await.unwrap();
    b.put_stream_finish(id).await.unwrap();
    assert_eq!(b.filename("export/a.csv").await.unwrap(), None);
    // 有原名：finish 落 sidecar，可回读（下载路由据此下发 Content-Disposition）
    let id2 = b
        .put_stream_open("export/b.csv", Some("text/csv"))
        .await
        .unwrap();
    b.put_stream_filename(id2, "orders-2026.csv").await.unwrap();
    b.put_stream_finish(id2).await.unwrap();
    assert_eq!(
        b.filename("export/b.csv").await.unwrap().as_deref(),
        Some("orders-2026.csv")
    );
    // set_filename（整段 put 回落路径）
    b.put("export/c.csv", b"y", Some("text/csv")).await.unwrap();
    b.set_filename("export/c.csv", "c-export.csv")
        .await
        .unwrap();
    assert_eq!(
        b.filename("export/c.csv").await.unwrap().as_deref(),
        Some("c-export.csv")
    );
    // 第二次流式不带原名：旧 sidecar 被清（不继承）
    let id3 = b
        .put_stream_open("export/b.csv", Some("text/csv"))
        .await
        .unwrap();
    b.put_stream_finish(id3).await.unwrap();
    assert_eq!(b.filename("export/b.csv").await.unwrap(), None);
}

#[tokio::test(flavor = "current_thread")]
async fn local_serve_returns_bytes_and_content_type() {
    let root = tmp_root();
    let b = LocalBlob::new(&root, "/v1/api").unwrap();
    b.put("d/e.txt", b"hello", Some("text/plain"))
        .await
        .unwrap();
    // serve 直出字节 + content_type
    let sv = b.serve("d/e.txt").await.unwrap();
    match sv {
        BlobServed::Bytes(bytes, ct) => {
            assert_eq!(bytes, b"hello".to_vec());
            assert_eq!(ct.as_deref(), Some("text/plain"));
        }
        BlobServed::Redirect(_) => panic!("local blob must inline-serve"),
    }
    // 越界 key 经 os_path 拒绝
    assert!(b.serve("../up").await.is_err());
}

/// ABI 10 流式上传（local）：chunk append → finish rename 转正 + ct sidecar；
/// abort 删临时文件；未知 upload id 明确报错；非法 key 拒绝。
#[tokio::test(flavor = "current_thread")]
async fn local_put_stream_roundtrip_abort_and_cleanup() {
    let root = tmp_root();
    let b = LocalBlob::new(&root, "/v1/api").unwrap();

    // 非法 key：open 即拒
    assert!(b.put_stream_open("../evil", None).await.is_err());

    // 正常路径：三段 chunk → finish；显式 ct（与推断不同）落 sidecar
    let id = b
        .put_stream_open("up/big.bin", Some("application/x-custom"))
        .await
        .unwrap();
    b.put_stream_chunk(id, b"chunk1-").await.unwrap();
    b.put_stream_chunk(id, b"chunk2").await.unwrap();
    b.put_stream_finish(id).await.unwrap();
    assert_eq!(
        b.get("up/big.bin").await.unwrap(),
        b"chunk1-chunk2".to_vec()
    );
    assert_eq!(
        b.content_type("up/big.bin").await.unwrap().as_deref(),
        Some("application/x-custom")
    );
    // finish 后再 chunk → 未知 id
    assert!(b.put_stream_chunk(id, b"x").await.is_err());

    // abort 路径：临时文件被清理，最终对象不存在
    let id2 = b.put_stream_open("up/aborted.bin", None).await.unwrap();
    b.put_stream_chunk(id2, b"partial").await.unwrap();
    b.put_stream_abort(id2).await.unwrap();
    assert!(b.get("up/aborted.bin").await.is_err());
    // 临时文件名前缀 .oj-tmp-upload- 不残留
    let leftovers: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".oj-tmp-upload")
        })
        .collect();
    assert!(
        leftovers.is_empty(),
        "abort 后临时文件必须清理: {leftovers:?}"
    );

    // 未知 id：finish/abort 明确报错（幂等友好，文案点名）
    let e = b
        .put_stream_finish(999)
        .await
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(e.contains("unknown upload"), "{e}");

    // 无 ct 的流式：靠扩展名推断
    let id3 = b.put_stream_open("up/pic.png", None).await.unwrap();
    b.put_stream_chunk(id3, b"PNG").await.unwrap();
    b.put_stream_finish(id3).await.unwrap();
    assert_eq!(
        b.content_type("up/pic.png").await.unwrap().as_deref(),
        Some("image/png")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn op_blob_upload_url_local_backend_errors_with_direct_put_hint() {
    let root = tmp_root();
    let local = LocalBlob::new(&root, "/v1/api").unwrap();
    let b = Bridge::with_dbs_and_loader(
        std::collections::HashMap::new(),
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
        None,
        Extras {
            blobs: Some(registry_with_default(Arc::new(local))),
            ..Default::default()
        },
    );
    // 缺省 opts = {"kind":"put"}；local 后端无预签名 → 错误文案指路直传 PUT 路由。
    let cap = b
        .run_with(
            r#"
                (async () => {
                    try {
                        await blob.uploadUrl("a/big.bin");
                        json.ok({ err: "" });
                    } catch (e) {
                        json.ok({ err: String(e) });
                    }
                })().catch((e) => json.fail(500, String(e)));
                "#,
            RequestInfo::default(),
        )
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&cap.body).unwrap();
    assert_eq!(v["code"], 0, "{v}");
    let err = v["data"]["err"].as_str().unwrap_or_default();
    assert!(
        err.contains("local blob backend has no upload presign")
            && err.contains("direct PUT upload route"),
        "{err}"
    );
}

/// ABI 11 复制（local）：字节不进 V8（`fs::copy`），**src 保留**，ct 随行。
#[tokio::test(flavor = "current_thread")]
async fn local_copy_keeps_src_and_carries_content_type() {
    let root = tmp_root();
    let b = LocalBlob::new(&root, "/v1/api").unwrap();
    b.put("tmp/a.bin", b"PAYLOAD", Some("application/x-foo"))
        .await
        .unwrap();
    b.copy("tmp/a.bin", "final/a.bin").await.unwrap();
    assert_eq!(b.get("final/a.bin").await.unwrap(), b"PAYLOAD".to_vec());
    // src 保留（copy 语义）
    assert_eq!(b.get("tmp/a.bin").await.unwrap(), b"PAYLOAD".to_vec());
    // ct sidecar 随行
    assert_eq!(
        b.content_type("final/a.bin").await.unwrap().as_deref(),
        Some("application/x-foo")
    );
    // 穿越拒绝（src / dst 双侧）
    for (s, d) in [
        ("../up", "ok"),
        ("ok", "../up"),
        ("a\\b", "ok"),
        ("ok", "a\\b"),
    ] {
        assert!(b.copy(s, d).await.is_err(), "{s} -> {d}");
    }
    // src 不存在 → 报错（不是静默建空对象）
    assert!(b.copy("nope", "final/nope").await.is_err());
    assert!(b.get("final/nope").await.is_err());
}

/// ABI 11 搬移（local）：src 消失；同目录走 rename、跨目录 copy + unlink。
#[tokio::test(flavor = "current_thread")]
async fn local_move_removes_src_same_and_cross_dir() {
    let root = tmp_root();
    let b = LocalBlob::new(&root, "/v1/api").unwrap();
    b.put("tmp/same.bin", b"SAME", Some("application/x-foo"))
        .await
        .unwrap();
    b.put("tmp/cross.bin", b"CROSS", None).await.unwrap();
    // 同目录（rename）
    b.move_to("tmp/same.bin", "tmp/renamed.bin").await.unwrap();
    assert_eq!(b.get("tmp/renamed.bin").await.unwrap(), b"SAME".to_vec());
    assert!(b.get("tmp/same.bin").await.is_err(), "src 必须消失");
    // 跨目录（copy + unlink；dst 父目录不存在也要建成）
    b.move_to("tmp/cross.bin", "deep/er/cross.bin")
        .await
        .unwrap();
    assert_eq!(b.get("deep/er/cross.bin").await.unwrap(), b"CROSS".to_vec());
    assert!(b.get("tmp/cross.bin").await.is_err());
    // src 的 ct sidecar 一并清掉
    assert_eq!(
        b.content_type("tmp/renamed.bin").await.unwrap().as_deref(),
        Some("application/x-foo")
    );
    // 穿越拒绝
    assert!(b.move_to("tmp/renamed.bin", "../up").await.is_err());
    assert!(b.get("tmp/renamed.bin").await.is_ok(), "失败不能吃 src");
}

/// `src == dst` 是 no-op——`fs::copy` 同文件语义未定义（会截断），必须显式挡掉。
#[tokio::test(flavor = "current_thread")]
async fn local_copy_and_move_are_noop_when_src_equals_dst() {
    let root = tmp_root();
    let b = LocalBlob::new(&root, "/v1/api").unwrap();
    b.put("a.bin", b"KEEPME", None).await.unwrap();
    b.copy("a.bin", "a.bin").await.unwrap();
    assert_eq!(b.get("a.bin").await.unwrap(), b"KEEPME".to_vec());
    b.move_to("a.bin", "a.bin").await.unwrap();
    assert_eq!(b.get("a.bin").await.unwrap(), b"KEEPME".to_vec());
}

/// ABI 11 区间读：短读截断、offset 过尾返回空、key 不存在报错、非法 key 拒绝。
#[tokio::test(flavor = "current_thread")]
async fn local_read_range_truncates_and_guards_keys() {
    let root = tmp_root();
    let b = LocalBlob::new(&root, "/v1/api").unwrap();
    b.put("d/blob", b"blobdata", None).await.unwrap();
    assert_eq!(
        b.read_range("d/blob", 0, 4).await.unwrap(),
        b"blob".to_vec()
    );
    assert_eq!(b.read_range("d/blob", 2, 3).await.unwrap(), b"obd".to_vec());
    // 越尾截断（只要 4 字节，只剩 2 字节）
    assert_eq!(b.read_range("d/blob", 6, 4).await.unwrap(), b"ta".to_vec());
    // offset 过尾 / len = 0 → 空
    assert_eq!(b.read_range("d/blob", 99, 4).await.unwrap(), b"".to_vec());
    assert_eq!(b.read_range("d/blob", 0, 0).await.unwrap(), b"".to_vec());
    assert_eq!(b.read_range("d/blob", 8, 1).await.unwrap(), b"".to_vec());
    // key 不存在 / 非法 key
    assert!(b.read_range("nope", 0, 4).await.is_err());
    assert!(b.read_range("../up", 0, 4).await.is_err());
    assert!(b.read_range("a\\b", 0, 4).await.is_err());
    // 越界 offset + 巨量 len 不能溢出 panic
    assert_eq!(
        b.read_range("d/blob", u64::MAX - 1, u64::MAX)
            .await
            .unwrap(),
        b"".to_vec()
    );
}

/// key 含空格 / 非 ASCII：`fs_path` 必须与 `put`/`get` 落盘位置一致（ABI 11 的三条
/// 路径都在文件系统层自己算路径，编码一分叉就打到别的文件上）。
#[tokio::test(flavor = "current_thread")]
async fn local_copy_move_read_range_with_non_ascii_and_space_keys() {
    let root = tmp_root();
    let b = LocalBlob::new(&root, "/v1/api").unwrap();
    let src = "tmp/报 告 v2.bin";
    b.put(src, b"BYTES", None).await.unwrap();
    b.copy(src, "final/报 告 v2.bin").await.unwrap();
    assert_eq!(
        b.get("final/报 告 v2.bin").await.unwrap(),
        b"BYTES".to_vec()
    );
    assert_eq!(b.read_range(src, 1, 2).await.unwrap(), b"YT".to_vec());
    b.move_to(src, "final/moved.bin").await.unwrap();
    assert_eq!(b.get("final/moved.bin").await.unwrap(), b"BYTES".to_vec());
    assert!(b.get(src).await.is_err());
}

/// JS 面：`blob.copy` / `blob.move` / `blob.readRange`（含非整数 offset 拒绝）。
#[tokio::test(flavor = "current_thread")]
async fn op_blob_copy_move_read_range_via_bridge() {
    let root = tmp_root();
    let local = LocalBlob::new(&root, "/v1/api").unwrap();
    let b = Bridge::with_dbs_and_loader(
        std::collections::HashMap::new(),
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
        None,
        Extras {
            blobs: Some(registry_with_default(Arc::new(local))),
            ..Default::default()
        },
    );
    let cap = b
            .run_with(
                r#"
                (async () => {
                    await blob.put("tmp/a.bin", new Uint8Array([1,2,3,4,5,6,7,8]), "application/x-bin");
                    await blob.copy("tmp/a.bin", "final/a.bin");
                    await blob.move("tmp/a.bin", "final/b.bin");
                    let srcGone = false;
                    try { await blob.get("tmp/a.bin"); } catch (e) { srcGone = true; }
                    const copied = Array.from(await blob.readRange("final/a.bin", 2, 3)).join(",");
                    const moved = Array.from(await blob.get("final/b.bin")).join(",");
                    let badOffset = "";
                    try { await blob.readRange("final/a.bin", 1.5, 4); } catch (e) { badOffset = String(e); }
                    let negative = "";
                    try { await blob.readRange("final/a.bin", -1, 4); } catch (e) { negative = String(e); }
                    json.ok({
                        copied, moved, srcGone,
                        ct: await blob.contentType("final/b.bin"),
                        badOffset, negative,
                    });
                })().catch((e) => json.fail(500, String(e)));
                "#,
                RequestInfo::default(),
            )
            .await
            .unwrap();
    let v: Value = serde_json::from_slice(&cap.body).unwrap();
    assert_eq!(v["code"], 0, "{v}");
    assert_eq!(v["data"]["copied"], "3,4,5", "{v}");
    assert_eq!(v["data"]["moved"], "1,2,3,4,5,6,7,8", "{v}");
    assert_eq!(v["data"]["srcGone"], true, "{v}");
    assert_eq!(v["data"]["ct"], "application/x-bin", "{v}");
    assert!(
        v["data"]["badOffset"]
            .as_str()
            .unwrap()
            .contains("offset must be a non-negative integer"),
        "{v}"
    );
    assert!(
        v["data"]["negative"]
            .as_str()
            .unwrap()
            .contains("offset must be a non-negative integer"),
        "{v}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn op_blob_content_type_via_bridge() {
    let root = tmp_root();
    let local = LocalBlob::new(&root, "/v1/api").unwrap();
    let b = Bridge::with_dbs_and_loader(
        std::collections::HashMap::new(),
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
        None,
        Extras {
            blobs: Some(registry_with_default(Arc::new(local))),
            ..Default::default()
        },
    );
    let cap = b
            .run_with(
                r#"
                (async () => {
                    await blob.put("js/a.bin", new Uint8Array([1]), "application/x-foo");
                    const explicit = await blob.contentType("js/a.bin");     // sidecar
                    const inferred = await blob.contentType("js/b.png");    // 未见过的 key → 扩展名推断
                    const missing = await blob.contentType("js/nope");      // 无 sidecar / 无扩展名 → null
                    json.ok({ explicit, inferred, missing });
                })().catch((e) => json.fail(500, String(e)));
                "#,
                RequestInfo::default(),
            )
            .await
            .unwrap();
    let v: Value = serde_json::from_slice(&cap.body).unwrap();
    assert_eq!(v["code"], 0, "{v}");
    assert_eq!(v["data"]["explicit"], "application/x-foo");
    assert_eq!(v["data"]["inferred"], "image/png");
    assert_eq!(v["data"]["missing"], "");
}

/// caps 探测（key="" 占位）必须先答能力再验 key——顺序反了会落静默兜底，
/// 把 local 真实的 returnsUnauthenticatedLink:true 吞成 false。
#[tokio::test(flavor = "current_thread")]
async fn local_url_caps_answered_before_key_validation() {
    let root = tmp_root();
    let b = LocalBlob::new(&root, "/v1/api").unwrap();
    let v = b
        .url_ex("", &serde_json::json!({"kind": "caps"}))
        .await
        .unwrap();
    assert_eq!(v["returnsUnauthenticatedLink"], true);
    assert_eq!(v["maxTtlSeconds"], 0);
    // 非 caps 路径仍先验 key：空 key 拒绝。
    assert!(
        b.url_ex("", &serde_json::json!({"kind": "share"}))
            .await
            .is_err()
    );
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// REQ-U5（v0.1.151 P2）chunk 写侧：put_stream ops JS 面 + lazy helper
// （readChunks / writeChunks）。两条 Rust 直呼腿走 run_with（op 信封 + 冻结文案）；
// 三条 JS 通道腿走 lazy 探针通道（P1a node_compat_tests 先例：自建 runtime +
// LocalBlob 装配 + core.createLazyLoader 拉 ext:bridge_ext/blob_chunks_impl.js）。
// ---------------------------------------------------------------------------

/// LocalBlob 装配为 "default" 后端的裸 Bridge（run_with / 探针 runtime 共用）。
fn blob_bridge(root: &std::path::Path) -> Bridge {
    let local = LocalBlob::new(root, "/v1/api").unwrap();
    Bridge::with_dbs_and_loader(
        std::collections::HashMap::new(),
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
        None,
        Extras {
            blobs: Some(registry_with_default(Arc::new(local))),
            ..Default::default()
        },
    )
}

/// blob 探针 runtime：装配 LocalBlob（temp root）+ spawn_runtime（与池同一入口）。
fn blob_probe_runtime() -> (std::path::PathBuf, deno_core::JsRuntime) {
    let root = tmp_root();
    let b = blob_bridge(&root);
    let rt = crate::bridge::runtime::spawn_runtime(&b.stable(), false, None);
    (root, rt)
}

/// 经 createLazyLoader 通道评估探针模块（探针体须 7-bit ASCII——ext 模块硬校验）。
/// 该通道只支持同步求值（deno_core 硬约束：lazy load 不支持 TLA），探针把 await
/// 工作包进 async IIFE、结果落 globalThis.__blobProbe，Rust 侧随后跑事件循环把
/// 在途 op 排空再取回（run_shim_probe 同形 + event loop 腿）。
async fn run_blob_probe(rt: &mut deno_core::JsRuntime, probe_body: &str) -> Value {
    let spec = "ext:bridge_ext/blob_probe.js";
    rt.lazy_load_es_module_with_code(spec, probe_body.to_string())
        .expect("probe module must load+evaluate");
    rt.run_event_loop(deno_core::PollEventLoopOptions::default())
        .await
        .expect("probe event loop");
    let global = rt
        .execute_script("blob_probe_read.js", "globalThis.__blobProbe")
        .expect("probe must publish __blobProbe");
    deno_core::scope!(scope, rt);
    let s = deno_core::v8::Local::new(scope, global)
        .to_string(scope)
        .expect("__blobProbe must be a string")
        .to_rust_string_lossy(scope);
    serde_json::from_str(&s).expect("probe payload must be valid JSON")
}

/// 8MiB/笔上限（op 层，触碰后端之前判，冻结文案逐字）：8MiB+1 拒且对象未转正；
/// 8MiB 恰好放行（边界是 `>` 不是 `>=`）。
#[tokio::test(flavor = "current_thread")]
async fn put_stream_chunk_over_limit_rejects() {
    let root = tmp_root();
    let b = blob_bridge(&root);
    let cap = b
        .run_with(
            r#"
                (async () => {
                    const LIMIT = 8 * 1024 * 1024;
                    const id = await blob.putStreamOpen("up/big.bin");
                    let err = "";
                    try {
                        await blob.putStreamChunk(id, new Uint8Array(LIMIT + 1));
                    } catch (e) {
                        err = e.message; // 冻结文案在 message 上，逐字校验
                    }
                    let gone = "";
                    try { await blob.get("up/big.bin"); gone = "present"; } catch (_) { gone = "absent"; }
                    await blob.putStreamAbort(id); // 清理拒收会话的临时文件
                    // 恰好 8MiB 放行（冻结上限是排除式的）
                    const id2 = await blob.putStreamOpen("up/exact.bin");
                    await blob.putStreamChunk(id2, new Uint8Array(LIMIT));
                    await blob.putStreamFinish(id2);
                    const exact = (await blob.readRange("up/exact.bin", 0, LIMIT)).length;
                    return json.ok({ err, gone, exact });
                })().catch((e) => json.fail(500, String(e)));
                "#,
            RequestInfo::default(),
        )
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&cap.body).unwrap();
    assert_eq!(v["code"], 0, "{v}");
    assert_eq!(
        v["data"]["err"], "blob put_stream_chunk: chunk exceeds 8MiB limit",
        "frozen oversize copy: {v}"
    );
    assert_eq!(
        v["data"]["gone"], "absent",
        "oversize chunk must not commit: {v}"
    );
    assert_eq!(
        v["data"]["exact"],
        8 * 1024 * 1024,
        "8MiB exactly passes: {v}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// finish 后 abort = Err（REQ-U5 台账项：不复写已转正对象；s3 NoSuchUpload 同语义），
/// 且 key 可 get、内容原样。
#[tokio::test(flavor = "current_thread")]
async fn abort_after_finish_is_error_and_key_intact() {
    let root = tmp_root();
    let b = blob_bridge(&root);
    let cap = b
        .run_with(
            r#"
                (async () => {
                    const id = await blob.putStreamOpen("up/keep.bin");
                    await blob.putStreamChunk(id, new Uint8Array([1, 2, 3, 4]));
                    await blob.putStreamFinish(id);
                    let abortErr = "";
                    try { await blob.putStreamAbort(id); } catch (e) { abortErr = e.message; }
                    const content = Array.from(await blob.get("up/keep.bin")).join(",");
                    return json.ok({ id: String(id), abortErr, content });
                })().catch((e) => json.fail(500, String(e)));
                "#,
            RequestInfo::default(),
        )
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&cap.body).unwrap();
    assert_eq!(v["code"], 0, "{v}");
    let id = v["data"]["id"].as_str().unwrap_or_default();
    assert_eq!(
        v["data"]["abortErr"],
        format!("blob put_stream_abort: upload {id} already finished"),
        "frozen abort-after-finish copy verbatim: {v}"
    );
    assert_eq!(
        v["data"]["content"], "1,2,3,4",
        "key intact after reject: {v}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// finish→finish→abort 三连（回归钉：二次 finish 走 already closed 失败臂**不得**
/// 抹掉一次 finish 留下的墓碑——否则 abort 退化为幂等成功、可复写已转正对象）。
/// 二次 finish = Err（逐字 already closed 文案），abort = Err（逐字冻结文案），
/// key 内容原样。
#[tokio::test(flavor = "current_thread")]
async fn finish_twice_then_abort_is_still_error_and_key_intact() {
    let root = tmp_root();
    let b = blob_bridge(&root);
    let cap = b
        .run_with(
            r#"
                (async () => {
                    const id = await blob.putStreamOpen("up/tomb.bin");
                    await blob.putStreamChunk(id, new Uint8Array([5, 6, 7, 8]));
                    await blob.putStreamFinish(id);
                    let finish2Err = "";
                    try { await blob.putStreamFinish(id); } catch (e) { finish2Err = e.message; }
                    let abortErr = "";
                    try { await blob.putStreamAbort(id); } catch (e) { abortErr = e.message; }
                    const content = Array.from(await blob.get("up/tomb.bin")).join(",");
                    return json.ok({ id: String(id), finish2Err, abortErr, content });
                })().catch((e) => json.fail(500, String(e)));
                "#,
            RequestInfo::default(),
        )
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&cap.body).unwrap();
    assert_eq!(v["code"], 0, "{v}");
    let id = v["data"]["id"].as_str().unwrap_or_default();
    assert_eq!(
        v["data"]["finish2Err"],
        format!("blob put_stream_finish: upload {id} already closed"),
        "second finish must fail with frozen already-closed copy: {v}"
    );
    assert_eq!(
        v["data"]["abortErr"],
        format!("blob put_stream_abort: upload {id} already finished"),
        "abort after double finish must keep the tombstone error: {v}"
    );
    assert_eq!(
        v["data"]["content"], "5,6,7,8",
        "key intact after tombstone kept: {v}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// 短读即停：7MiB 载荷 + 4MiB chunk → 两块 [4MiB, 3MiB]（短块仍 yield，done:false），
/// 第三次 next done:true。
#[tokio::test(flavor = "current_thread")]
async fn read_chunks_stops_on_short_read() {
    let (_root, mut rt) = blob_probe_runtime();
    let v = run_blob_probe(
        &mut rt,
        r#"import { core } from "ext:core/mod.js";
const h = core.createLazyLoader("ext:bridge_ext/blob_chunks_impl.js")();
(async () => {
  const M = 1024 * 1024;
  const payload = new Uint8Array(7 * M);
  for (let i = 0; i < payload.length; i++) payload[i] = i & 0xff;
  await globalThis.blob.put("rc/src.bin", payload);
  const it = h.readChunks("rc/src.bin", { chunkBytes: 4 * M });
  const r1 = await it.next();
  const r2 = await it.next();
  const r3 = await it.next();
  globalThis.__blobProbe = JSON.stringify({
    l1: r1.value.length, l2: r2.value.length,
    d1: r1.done === false, d2: r2.done === false, d3: r3.done === true,
    b0: r1.value[0], bl: r1.value[4 * M - 1], s0: r2.value[0], sl: r2.value[3 * M - 1],
  });
})();"#,
    )
    .await;
    assert_eq!(v["l1"], 4 * 1024 * 1024, "first block is 4MiB: {v}");
    assert_eq!(
        v["l2"],
        3 * 1024 * 1024,
        "second block is the 3MiB tail: {v}"
    );
    assert_eq!(v["d1"], true, "full block keeps going: {v}");
    assert_eq!(
        v["d2"], true,
        "short block still yields (done on NEXT next): {v}"
    );
    assert_eq!(v["d3"], true, "third next is done: {v}");
    // 内容抽查：pattern i & 0xff 在两块的首尾字节
    assert_eq!(v["b0"], 0);
    assert_eq!(v["bl"], 255);
    assert_eq!(v["s0"], 0);
    assert_eq!(v["sl"], 255);
}

/// 流式往返：writeChunks 3 笔（1MiB/2MiB/0.5MiB）→ readChunks 全量 → 滚动 FNV-1a
/// 校验和相等 + bytes 计数正确（逐笔过 op，不整段进 helper）。
#[tokio::test(flavor = "current_thread")]
async fn write_chunks_roundtrip_streaming() {
    let (_root, mut rt) = blob_probe_runtime();
    let v = run_blob_probe(
        &mut rt,
        r#"import { core } from "ext:core/mod.js";
const h = core.createLazyLoader("ext:bridge_ext/blob_chunks_impl.js")();
(async () => {
  const M = 1024 * 1024;
  const mk = (n, a, b) => { const u = new Uint8Array(n); for (let i = 0; i < n; i++) u[i] = (i * a + b) & 0xff; return u; };
  const c1 = mk(M, 7, 1), c2 = mk(2 * M, 13, 5), c3 = mk(M / 2, 29, 11);
  const fnv = (u8, s) => { let x = s >>> 0; for (let i = 0; i < u8.length; i++) { x ^= u8[i]; x = Math.imul(x, 16777619) >>> 0; } return x >>> 0; };
  const SEED = 2166136261;
  const srcSum = fnv(c3, fnv(c2, fnv(c1, SEED)));
  const w = await h.writeChunks("wc/out.bin", [c1, c2, c3]);
  let sum = SEED, total = 0;
  for await (const blk of h.readChunks("wc/out.bin", { chunkBytes: M })) {
    sum = fnv(blk, sum);
    total += blk.length;
  }
  globalThis.__blobProbe = JSON.stringify({
    bytes: w.bytes, total, srcTotal: c1.length + c2.length + c3.length, srcSum, sum,
  });
})();"#,
    )
    .await;
    let total = 3 * 1024 * 1024 + 512 * 1024;
    assert_eq!(v["bytes"], total, "writeChunks counts bytes: {v}");
    assert_eq!(v["total"], total, "readChunks reassembles full length: {v}");
    assert_eq!(v["srcTotal"], total);
    assert_eq!(v["sum"], v["srcSum"], "rolling FNV-1a must match: {v}");
}

/// bootstrap blob global 四方法冒烟（typeof === function；懒加载 helper 通道同场）。
#[tokio::test(flavor = "current_thread")]
async fn blob_global_methods_present() {
    let (_root, mut rt) = blob_probe_runtime();
    let v = run_blob_probe(
        &mut rt,
        r#"import { core } from "ext:core/mod.js";
const g = globalThis.blob;
globalThis.__blobProbe = JSON.stringify({
  open: typeof g.putStreamOpen, chunk: typeof g.putStreamChunk,
  fin: typeof g.putStreamFinish, abort: typeof g.putStreamAbort,
});"#,
    )
    .await;
    assert_eq!(v["open"], "function", "{v}");
    assert_eq!(v["chunk"], "function", "{v}");
    assert_eq!(v["fin"], "function", "{v}");
    assert_eq!(v["abort"], "function", "{v}");
}

// ---------------------------------------------------------------------------
// REQ-U5（v0.1.152 P3 接线项）：readChunks / writeChunks 暴露为 blob global
// 方法（handler/worker 通用）——v0.1.151 的「仅探针可达」披露解除。直调腿走
// run_with（业务 handler 形态），通道护栏断言 bootstrap 只允许 createLazyLoader
// 引用形态（静态 import 会把 impl 拉进每个池化 runtime 的 ESM 图，冷启动回归）。
// ---------------------------------------------------------------------------

/// blob global 直调往返（业务 handler 形态）：writeChunks 两笔产块 + for await
/// readChunks 全量回收，bytes 计数 / 总长 / 首尾字节抽查；helper 是 async 形态。
#[tokio::test(flavor = "current_thread")]
async fn blob_read_chunks_reachable_from_handler() {
    let root = tmp_root();
    let b = blob_bridge(&root);
    let cap = b
        .run_with(
            r#"
                (async () => {
                    const M = 1024 * 1024;
                    const mk = (n, a) => { const u = new Uint8Array(n); for (let i = 0; i < n; i++) u[i] = (i * a) & 0xff; return u; };
                    const c1 = mk(2 * M, 7), c2 = mk(M, 13);
                    const w = await blob.writeChunks("rx/out.bin", [c1, c2], { contentType: "application/octet-stream" });
                    let total = 0, first = -1, last = -1;
                    for await (const blk of blob.readChunks("rx/out.bin", { chunkBytes: M })) {
                        if (first < 0) first = blk[0];
                        last = blk[blk.length - 1];
                        total += blk.length;
                    }
                    return json.ok({
                        bytes: w.bytes, total, first, last,
                        rc: typeof blob.readChunks, wc: typeof blob.writeChunks,
                    });
                })().catch((e) => json.fail(500, String(e)));
                "#,
            RequestInfo::default(),
        )
        .await
        .unwrap();
    let v: Value = serde_json::from_slice(&cap.body).unwrap();
    assert_eq!(v["code"], 0, "{v}");
    assert_eq!(
        v["data"]["rc"], "function",
        "readChunks on blob global: {v}"
    );
    assert_eq!(
        v["data"]["wc"], "function",
        "writeChunks on blob global: {v}"
    );
    assert_eq!(
        v["data"]["bytes"],
        3 * 1024 * 1024,
        "writeChunks returns byte count: {v}"
    );
    assert_eq!(
        v["data"]["total"],
        3 * 1024 * 1024,
        "for await readChunks reassembles full length: {v}"
    );
    assert_eq!(v["data"]["first"], 0, "{v}");
    assert_eq!(v["data"]["last"], ((1024 * 1024 - 1) * 13) & 0xff, "{v}");
    let _ = std::fs::remove_dir_all(&root);
}

/// 通道护栏：bootstrap.js 到 blob_chunks_impl 只允许 createLazyLoader 引用形态
/// （静态 import / 静态图出现即冷启动回归——sql_parse_impl 先例同款红线）。
#[test]
fn blob_chunks_methods_lazy_not_static() {
    let src = include_str!("bootstrap.js");
    assert!(
        src.contains("core.createLazyLoader(\"ext:bridge_ext/blob_chunks_impl.js\")"),
        "blob chunk helper must be reached only via createLazyLoader"
    );
    let static_import = src
        .lines()
        .any(|l| l.trim_start().starts_with("import") && l.contains("blob_chunks_impl"));
    assert!(
        !static_import,
        "blob_chunks_impl must never enter the static bootstrap ESM graph"
    );
}
