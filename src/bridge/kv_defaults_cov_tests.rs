use super::*;

struct DummyKV;

#[async_trait]
impl KVStore for DummyKV {
    async fn get(&self, _k: &str) -> BridgeResult<Option<String>> {
        Ok(None)
    }
    async fn set(&self, _k: &str, _v: &str) -> BridgeResult<()> {
        Ok(())
    }
    async fn del(&self, _k: &str) -> BridgeResult<()> {
        Ok(())
    }
}

#[tokio::test(flavor = "current_thread")]
async fn kv_store_default_unsupported_methods() {
    let kv = DummyKV;
    assert!(
        kv.expire("a", std::time::Duration::from_secs(1))
            .await
            .is_err()
    );
    assert!(kv.incr("a").await.is_err());
    assert!(kv.cas("a", None, Some("1"), None).await.is_err());
    assert!(kv.setnx("a", "1", None).await.is_err());
    assert!(kv.getset("a", "1", None).await.is_err());
}
