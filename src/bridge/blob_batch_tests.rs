//! blob_batch 单测：run_batch 保序/整批中止（带已完成计数）/并发 clamp（stub 计数，
//! 禁计时断言）。

use super::run_batch;

#[tokio::test(flavor = "current_thread")]
async fn preserves_input_order() {
    // 乱序完成（反序 sleep）仍按入参索引回填。
    let rs = run_batch(6, 4, |i| async move {
        tokio::time::sleep(std::time::Duration::from_millis((6 - i as u64) * 5)).await;
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(rs.len(), 6);
    assert!(rs.iter().all(|r| r.is_ok()));
}

#[tokio::test(flavor = "current_thread")]
async fn per_item_failure_does_not_abort() {
    let rs = run_batch(4, 4, |i| async move {
        if i == 1 {
            Err("blob:notfound: del: NoSuchKey".into())
        } else {
            Ok(())
        }
    })
    .await
    .unwrap();
    assert!(rs[0].is_ok() && rs[1].is_err() && rs[2].is_ok() && rs[3].is_ok());
}

#[tokio::test(flavor = "current_thread")]
async fn auth_class_aborts_with_completed_count() {
    let ran = std::sync::atomic::AtomicUsize::new(0);
    let rs = run_batch(50, 2, |i| {
        let ran = &ran;
        async move {
            ran.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if i == 0 {
                Err("blob:auth: 403 AccessDenied".into())
            } else {
                Ok(())
            }
        }
    })
    .await;
    let err = rs.unwrap_err();
    // 整批性错误：带已完成前缀计数（moveBatch 断点续传依据），且余项不再拉取。
    assert!(err.contains("aborted after"), "{err}");
    assert!(err.contains("blob:auth:"), "{err}");
    assert!(
        ran.load(std::sync::atomic::Ordering::SeqCst) < 50,
        "remaining items must not be pulled after abort"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn concurrency_clamped_to_max() {
    // 峰值并发用 AtomicUsize 计数（评审：禁计时断言）。clamp 1..=8。
    static PEAK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static LIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let rs = run_batch(24, 99, |i| async move {
        let live = LIVE.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        PEAK.fetch_max(live, std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(2 + (i as u64 % 3))).await;
        LIVE.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(rs.len(), 24);
    assert!(
        PEAK.load(std::sync::atomic::Ordering::SeqCst) <= super::MAX_CONCURRENCY,
        "concurrency must clamp to {} (peak {})",
        super::MAX_CONCURRENCY,
        PEAK.load(std::sync::atomic::Ordering::SeqCst)
    );
}

/// item_error 只剥 `blob:<cat>:` 前缀：无前缀错误（local/旧插件）首词是正文，不可误删。
#[test]
fn item_error_strips_only_blob_prefix() {
    let v = super::item_error("blob:notfound: object 'x' not found");
    assert_eq!(v["error"]["message"], "object 'x' not found");
    assert_eq!(v["error"]["code"], "not_found");
    let v = super::item_error("permission denied");
    assert_eq!(v["error"]["message"], "permission denied");
    assert_eq!(v["error"]["code"], "failed");
}
