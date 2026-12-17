use super::*;

/// B4/C5 版本视图腿：`OJ_TEST_S3_VER = endpoint|bucket|region|access|secret|path_style`
///（指向开 versioning 的桶）未设 → 诚实 skip。put→overwrite→delete 后断言
/// DeleteMarker 条目 + versionId 唯一 + isLatest 唯一，lastModifiedMs 倒序。
#[tokio::test(flavor = "multi_thread")]
async fn real_versions_view() {
    let Ok(d) = std::env::var("OJ_TEST_S3_VER") else {
        eprintln!("skip: OJ_TEST_S3_VER unset");
        return;
    };
    let p: Vec<&str> = d.split('|').collect();
    if p.len() < 5 {
        eprintln!("skip: OJ_TEST_S3_VER malformed");
        return;
    }
    let cfg = S3Cfg {
        endpoint: Some(p[0].into()),
        bucket: Some(p[1].into()),
        region: Some(p[2].into()),
        access_key: Some(p[3].into()),
        secret_key: Some(p[4].into()),
        path_style: p.get(5).map(|s| *s == "true").unwrap_or(true),
        ..Default::default()
    };
    let _ = init(
        RArc::new(HostContext {
            log: crate::tests::test_log,
            deliver: crate::tests::test_deliver,
        }),
        RString::from("{}"),
    );
    let out = drive(&mut connect(
        RString::from("test"),
        RString::from(serde_json::to_string(&cfg).unwrap()),
    ))
    .await
    .expect("connect");
    let h = serde_json::from_slice::<serde_json::Value>(&out).unwrap()["handle"]
        .as_u64()
        .unwrap();
    let key = format!("oj-test/v{}.txt", std::process::id());
    drive(&mut put(
        h,
        RString::from(key.as_str()),
        crate::tests::rbytes(b"v1"),
        RString::from("text/plain"),
    ))
    .await
    .expect("put v1");
    drive(&mut put(
        h,
        RString::from(key.as_str()),
        crate::tests::rbytes(b"v2-longer"),
        RString::from("text/plain"),
    ))
    .await
    .expect("put v2");
    drive(&mut del(h, RString::from(key.as_str())))
        .await
        .expect("del (write marker)");
    let out = drive(&mut versions(
        h,
        RString::from(key.as_str()),
        RString::from("{}"),
    ))
    .await
    .expect("versions");
    let rows: Vec<serde_json::Value> =
        serde_json::from_slice::<serde_json::Value>(&out).unwrap()["versions"]
            .as_array()
            .unwrap()
            .clone();
    // 2 版本 + 1 delete marker。
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(
        rows[0]["isDeleteMarker"] == true,
        "delete marker must be flagged (latest)"
    );
    assert_eq!(rows[0]["isLatest"], true);
    // isLatest 全列表唯一。
    let latest = rows.iter().filter(|r| r["isLatest"] == true).count();
    assert_eq!(latest, 1);
    // versionId 唯一。
    let mut vids: Vec<&str> = rows
        .iter()
        .map(|r| r["versionId"].as_str().unwrap())
        .collect();
    vids.sort_unstable();
    vids.dedup();
    assert_eq!(vids.len(), 3);
    // 倒序。
    let mss: Vec<u64> = rows
        .iter()
        .map(|r| r["lastModifiedMs"].as_u64().unwrap())
        .collect();
    assert!(mss.windows(2).all(|w| w[0] >= w[1]), "{mss:?}");
    // 清理：逐版本删（abort 语义简单化——版本桶对象删两次清掉真实版本）。
    for _r in &rows {
        let _ = drive(&mut del(h, RString::from(key.as_str()))).await;
    }
    close(h);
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
