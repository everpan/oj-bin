use super::*;

#[tokio::test(flavor = "current_thread")]
async fn redact_utf8_widths_and_has_runtime_grant_false() {
    let r = redact_sql("SELECT '中文é😀', password='pw' -- tail\n/* blk */ secret=1");
    assert!(!r.contains("pw"));
    let b = crate::bridge::Bridge::new(
        std::sync::Arc::new(crate::bridge::InMemoryAccessor::new()),
        std::sync::Arc::new(crate::bridge::InMemoryKV::new()),
    );
    assert!(!has_runtime_grant(&b.stable(), "definitely-not-granted"));
}
