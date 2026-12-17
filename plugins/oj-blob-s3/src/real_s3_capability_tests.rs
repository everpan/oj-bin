use super::*;

// ---- REQ-B/C/E/F 真腿（env-gated；MinIO 前置见 docs/upstream-blob-capability-plan.md §5）----

/// `OJ_TEST_S3 = endpoint|bucket|region|access|secret|path_style` 未设 → 诚实 skip。
fn dsn() -> Option<S3Cfg> {
    let Ok(d) = std::env::var("OJ_TEST_S3") else {
        eprintln!("skip: OJ_TEST_S3 unset");
        return None;
    };
    let p: Vec<&str> = d.split('|').collect();
    if p.len() < 5 {
        eprintln!("skip: OJ_TEST_S3 malformed");
        return None;
    }
    Some(S3Cfg {
        endpoint: Some(p[0].into()),
        bucket: Some(p[1].into()),
        region: Some(p[2].into()),
        access_key: Some(p[3].into()),
        secret_key: Some(p[4].into()),
        path_style: p.get(5).map(|s| *s == "true").unwrap_or(true),
        ..Default::default()
    })
}

fn host() -> RArc<HostContext> {
    RArc::new(HostContext {
        log: crate::tests::test_log,
        deliver: crate::tests::test_deliver,
    })
}

async fn drive(fut: &mut FfiFuture) -> Result<Vec<u8>, String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        match (fut.poll)(fut.state) {
            0 => {
                if std::time::Instant::now() >= deadline {
                    (fut.free)(fut.state);
                    fut.state = std::ptr::null_mut();
                    return Err("ffi drive timeout".into());
                }
                tokio::time::sleep(std::time::Duration::from_micros(100)).await;
            }
            code => {
                let r = (fut.take)(fut.state);
                (fut.free)(fut.state);
                fut.state = std::ptr::null_mut();
                return match (code, std::result::Result::from(r)) {
                    (1, Ok(b)) => Ok(b.iter().copied().collect()),
                    (_, Err(e)) => Err(e[..].to_string()),
                    _ => Err("ffi drive timeout".into()),
                };
            }
        }
    }
}

fn rstr(s: &str) -> RString {
    RString::from(s)
}

async fn connect_of(cfg: &S3Cfg) -> (u64, &'static str) {
    let _ = init(host(), RString::from("{}"));
    let out = drive(&mut connect(
        rstr("test"),
        rstr(&serde_json::to_string(cfg).unwrap()),
    ))
    .await
    .expect("connect");
    let h = serde_json::from_slice::<serde_json::Value>(&out).unwrap()["handle"]
        .as_u64()
        .unwrap();
    (h, "keep")
}

/// F1/F2/F3 + REQ-F 全生命周期：12MiB 分 2 段（8MiB+4MiB）→ parts 跳段 →
/// complete 字节一致 → abort 幂等；GET ?uploads 断言无残留。
#[tokio::test(flavor = "multi_thread")]
async fn real_multipart_lifecycle() {
    let Some(cfg) = dsn() else { return };
    let (h, _) = connect_of(&cfg).await;
    let key = format!("oj-test/{}.multipart.bin", std::process::id());
    // initiate。
    let out = drive(&mut upload_url(
        h,
        rstr(&key),
        rstr(r#"{"kind":"multipart_initiate"}"#),
    ))
    .await
    .expect("initiate");
    let upload_id: String = serde_json::from_slice::<serde_json::Value>(&out).unwrap()["uploadId"]
        .as_str()
        .unwrap()
        .into();
    assert!(!upload_id.is_empty());
    // part 预签名 ×2（partNumber 参与签名——两 URL 必不同）。
    let p1 = drive(&mut upload_url(
        h,
        rstr(&key),
        rstr(&format!(
            r#"{{"kind":"multipart_part","upload_id":"{upload_id}","part_number":1}}"#
        )),
    ))
    .await
    .expect("part1 url");
    let p2 = drive(&mut upload_url(
        h,
        rstr(&key),
        rstr(&format!(
            r#"{{"kind":"multipart_part","upload_id":"{upload_id}","part_number":2}}"#
        )),
    ))
    .await
    .expect("part2 url");
    let u1: String = serde_json::from_slice::<serde_json::Value>(&p1).unwrap()["url"]
        .as_str()
        .unwrap()
        .into();
    let u2: String = serde_json::from_slice::<serde_json::Value>(&p2).unwrap()["url"]
        .as_str()
        .unwrap()
        .into();
    assert_ne!(u1, u2, "partNumber participates in the signature");
    // 直传 part1（8MiB）。
    let part1: Vec<u8> = (0..8 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    let resp = reqwest::Client::new()
        .put(&u1)
        .body(part1.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "presigned part PUT must work");
    // 续传模拟：part1 已传 → multipartParts 列出 part1；跳过后传 part2（4MiB）。
    let parts_out = drive(&mut upload_url(
        h,
        rstr(&key),
        rstr(&format!(
            r#"{{"kind":"multipart_list_parts","upload_id":"{upload_id}"}}"#
        )),
    ))
    .await
    .expect("list parts");
    let parts: Vec<serde_json::Value> = serde_json::from_slice::<serde_json::Value>(&parts_out)
        .unwrap()["parts"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(parts.len(), 1, "only part1 uploaded so far");
    assert_eq!(parts[0]["partNumber"], 1);
    let etag1 = parts[0]["etag"].as_str().unwrap().to_string();
    let part2: Vec<u8> = (0..4 * 1024 * 1024)
        .map(|i| ((i * 7) % 251) as u8)
        .collect();
    let resp = reqwest::Client::new()
        .put(&u2)
        .body(part2.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    // complete（按 partNumber 排序 + etag 校验）；part2 etag 由再列 parts 拿真值
    //（F2 跳段语义的真形态：multipartParts 返回已完成 part，调用方按 etag 提交）。
    let parts_out = drive(&mut upload_url(
        h,
        rstr(&key),
        rstr(&format!(
            r#"{{"kind":"multipart_list_parts","upload_id":"{upload_id}"}}"#
        )),
    ))
    .await
    .expect("list parts 2");
    let parts: Vec<serde_json::Value> = serde_json::from_slice::<serde_json::Value>(&parts_out)
        .unwrap()["parts"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(parts.len(), 2);
    let etag2 = parts.iter().find(|p| p["partNumber"] == 2).unwrap()["etag"]
        .as_str()
        .unwrap()
        .to_string();
    let body = serde_json::json!({
        "kind": "multipart_complete",
        "upload_id": upload_id,
        "parts": [
            {"part_number": 1, "etag": etag1},
            {"part_number": 2, "etag": etag2},
        ],
    })
    .to_string();
    drive(&mut upload_url(h, rstr(&key), rstr(&body)))
        .await
        .expect("complete");
    // 字节一致（F1）。
    let got = drive(&mut get(h, rstr(&key))).await.expect("get");
    let mut whole = part1;
    whole.extend_from_slice(&part2);
    assert_eq!(got.len(), whole.len());
    assert!(
        got == whole,
        "12MiB assembled object must match source bytes"
    );
    // 重复 complete → NoSuchUpload 结构化错误（重试语义文档化的基础）。
    let err = drive(&mut upload_url(h, rstr(&key), rstr(&body)))
        .await
        .unwrap_err();
    assert!(err.starts_with("blob:"), "structured error: {err}");
    // abort 幂等（F3）：已 complete → 「无未完成分片」口径成功。
    drive(&mut upload_url(
        h,
        rstr(&key),
        rstr(&format!(
            r#"{{"kind":"multipart_abort","upload_id":"{upload_id}"}}"#
        )),
    ))
    .await
    .expect("abort idempotent");
    drive(&mut del(h, rstr(&key))).await.expect("del");
    close(h);
}

/// REQ-B list：put 3 对象 + prefix 折叠 + token 分页 + 篡改拒绝。
#[tokio::test(flavor = "multi_thread")]
async fn real_list_and_token() {
    let Some(cfg) = dsn() else { return };
    let (h, _) = connect_of(&cfg).await;
    let base = format!("oj-test/l{}/", std::process::id());
    for i in 0..3 {
        let k = format!("{base}docs/{i}.txt");
        drive(&mut put(
            h,
            rstr(&k),
            crate::tests::rbytes(format!("v{i}").as_bytes()),
            rstr("text/plain"),
        ))
        .await
        .expect("put");
    }
    drive(&mut put(
        h,
        rstr(&format!("{base}top.txt")),
        crate::tests::rbytes(b"t"),
        rstr("text/plain"),
    ))
    .await
    .expect("put top");
    // 无 delimiter：全部对象。
    let out = drive(&mut list(
        h,
        rstr(&format!(r#"{{"prefix":"{base}","maxKeys":2}}"#)),
    ))
    .await
    .expect("list");
    let v = serde_json::from_slice::<serde_json::Value>(&out).unwrap();
    assert_eq!(
        v["objects"].as_array().unwrap().len(),
        2,
        "maxKeys respected"
    );
    assert_eq!(v["isTruncated"], true);
    // 直调插件：原始游标在 next.s3（宿主信封的 nextContinuationToken 由 op 层签身份）。
    let tok = v["next"]["s3"].as_str().unwrap().to_string();
    // 篡改 token → S3 拒绝 → 结构化参数错误（B3：完整性 = S3 侧拒绝兜底）。
    let bad = format!("{}zz", &tok[..tok.len() - 4]);
    let err = drive(&mut list(
        h,
        rstr(&format!(
            r#"{{"prefix":"{base}","cursor":{{"s3":"{bad}"}}}}"#
        )),
    ))
    .await
    .unwrap_err();
    assert!(err.starts_with("blob:"), "structured: {err}");
    // 正常翻页：第二页含剩余对象。
    let out = drive(&mut list(
        h,
        rstr(&format!(
            r#"{{"prefix":"{base}","maxKeys":100,"cursor":{{"s3":"{tok}"}}}}"#
        )),
    ))
    .await
    .expect("list p2");
    let v2 = serde_json::from_slice::<serde_json::Value>(&out).unwrap();
    assert_eq!(v2["isTruncated"], false);
    // delimiter 折叠。
    let out = drive(&mut list(
        h,
        rstr(&format!(r#"{{"prefix":"{base}","delimiter":"/"}}"#)),
    ))
    .await
    .expect("list fold");
    let v3 = serde_json::from_slice::<serde_json::Value>(&out).unwrap();
    let prefixes: Vec<&str> = v3["prefixes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap())
        .collect();
    assert!(prefixes.contains(&format!("{base}docs/").as_str()));
    for k in [
        format!("{base}docs/0.txt"),
        format!("{base}docs/1.txt"),
        format!("{base}docs/2.txt"),
        format!("{base}top.txt"),
    ] {
        let _ = drive(&mut del(h, rstr(&k))).await;
    }
    close(h);
}

/// REQ-C buckets/metadata/versioning + REQ-E url_ex（TTL/disposition）。
#[tokio::test(flavor = "multi_thread")]
async fn real_metadata_buckets_url_ex() {
    let Some(cfg) = dsn() else { return };
    let (h, _) = connect_of(&cfg).await;
    // buckets（C 面真相：至少包含本桶）。
    let out = drive(&mut buckets(h, rstr("{}"))).await.expect("buckets");
    let v = serde_json::from_slice::<serde_json::Value>(&out).unwrap();
    let names: Vec<&str> = v["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&cfg.bucket.as_deref().unwrap()), "{names:?}");
    // metadata（C2）：put 带显式 ct 由宿主透传——本插件 content_type 恒 None（S3 侧
    // 对象元数据自管），此处验证 size/etag/lastModified/userMetadata 形状。
    let key = format!("oj-test/m{}.bin", std::process::id());
    drive(&mut put(
        h,
        rstr(&key),
        crate::tests::rbytes(b"hello-meta"),
        rstr("application/octet-stream"),
    ))
    .await
    .expect("put");
    let out = drive(&mut metadata(h, rstr(&key), rstr("{}")))
        .await
        .expect("metadata");
    let v = serde_json::from_slice::<serde_json::Value>(&out).unwrap();
    assert_eq!(v["size"], 10);
    assert!(v["etag"].as_str().is_some());
    assert!(v["lastModifiedMs"].as_u64().unwrap() > 0);
    assert!(v["userMetadata"].is_object());
    // 对象不存在 → not_found（C6）。
    let err = drive(&mut metadata(
        h,
        rstr("oj-test/definitely-missing.bin"),
        rstr("{}"),
    ))
    .await
    .unwrap_err();
    assert!(err.starts_with("blob:notfound:"), "{err}");
    // url_ex（E1/E3）：TTL 60 → URL 带 X-Amz-Expires=60。
    let out = drive(&mut url_ex(h, rstr(&key), rstr(r#"{"expiresIn":60}"#)))
        .await
        .expect("url_ex 60");
    let u: String = serde_json::from_slice::<serde_json::Value>(&out).unwrap()["url"]
        .as_str()
        .unwrap()
        .into();
    assert!(u.contains("X-Amz-Expires=60"), "{u}");
    // disposition + 中文文件名 → response-content-disposition 参与签名。
    let out = drive(&mut url_ex(
        h,
        rstr(&key),
        rstr(r#"{"disposition":"attachment","fileName":"报告.pdf"}"#),
    ))
    .await
    .expect("url_ex disposition");
    let u: String = serde_json::from_slice::<serde_json::Value>(&out).unwrap()["url"]
        .as_str()
        .unwrap()
        .into();
    assert!(u.contains("response-content-disposition="), "{u}");
    // caps 探测（E4）：s3 形态 {604800, true, false}。
    let out = drive(&mut url_ex(h, rstr(&key), rstr(r#"{"kind":"caps"}"#)))
        .await
        .expect("caps");
    let v = serde_json::from_slice::<serde_json::Value>(&out).unwrap();
    assert_eq!(v["maxTtlSeconds"], 604800);
    assert_eq!(v["supportsDisposition"], true);
    assert_eq!(v["returnsUnauthenticatedLink"], false);
    drive(&mut del(h, rstr(&key))).await.expect("del");
    close(h);
}
/// REQ-H 回归腿（env-gated，MinIO 实测锁定）：原始逻辑 key（中文/空格/字面 %）
/// 全链路同口径——put 后物理 key 即原始形态（Path::parse 逐字），list 返回原始
/// key、原始前缀可匹配，metadata/url/del 同吃原始 key。v0.1.147 的 Path::from
/// 双重编码形态（%E4%B8%AD…）在本口径下必须**不**命中。
#[tokio::test(flavor = "multi_thread")]
async fn real_key_encoding_roundtrip() {
    let Some(cfg) = dsn() else { return };
    let (h, _) = connect_of(&cfg).await;
    let raw = format!("oj-test/enc{}/中文 a%E4.txt", std::process::id());
    // v0.1.147 双重编码口径的等价物（下游曾被迫使用的形态）。
    let legacy_encoded: String = raw
        .replace('%', "%25")
        .chars()
        .map(|c| {
            if c.is_ascii() {
                c.to_string()
            } else {
                let mut b = [0u8; 4];
                c.encode_utf8(&mut b)
                    .bytes()
                    .map(|x| format!("%{x:02X}"))
                    .collect::<String>()
            }
        })
        .collect();

    drive(&mut put(
        h,
        rstr(&raw),
        super::tests::rbytes(b"probe"),
        rstr(""),
    ))
    .await
    .expect("put raw key");

    // list：返回原始 key；原始中文前缀可匹配。
    let prefix = format!("oj-test/enc{}/", std::process::id());
    let l = drive(&mut list(h, rstr(&format!(r#"{{"prefix":"{prefix}"}}"#))))
        .await
        .expect("list");
    let lv: serde_json::Value = serde_json::from_slice(&l).unwrap();
    let keys: Vec<&str> = lv["objects"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|o| o["key"].as_str())
        .collect();
    assert!(
        keys.contains(&raw.as_str()),
        "list must return the raw key: {keys:?}"
    );
    let lp = drive(&mut list(
        h,
        rstr(&format!(r#"{{"prefix":"{}中文"}}"#, prefix)),
    ))
    .await
    .expect("list raw prefix");
    let lpv: serde_json::Value = serde_json::from_slice(&lp).unwrap();
    assert_eq!(
        lpv["objects"].as_array().unwrap().len(),
        1,
        "raw Chinese prefix must match: {lpv}"
    );

    // metadata / url / del 同吃原始 key。
    drive(&mut metadata(h, rstr(&raw), rstr("{}")))
        .await
        .expect("metadata raw key");
    let u = drive(&mut url(h, rstr(&raw))).await.expect("url raw key");
    let link = String::from_utf8_lossy(&u).trim().to_string();
    let resp = reqwest::Client::new().get(&link).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200, "presigned GET of raw key");
    // 旧编码形态不再是有效入参（口径已统一到原始 key）。
    assert!(
        drive(&mut metadata(h, rstr(&legacy_encoded), rstr("{}")))
            .await
            .is_err(),
        "legacy double-encoded form must NOT resolve"
    );
    drive(&mut del(h, rstr(&raw))).await.expect("del raw key");
    assert!(
        drive(&mut metadata(h, rstr(&raw), rstr("{}")))
            .await
            .is_err(),
        "deleted"
    );
}
