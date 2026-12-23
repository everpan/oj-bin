use super::*;

struct BareBroker;
#[async_trait]
impl EventBroker for BareBroker {
    async fn publish(&self, _t: &str, _d: &BusPayload) -> BridgeResult<usize> {
        Ok(0)
    }
    async fn subscribe(
        &self,
        _t: &str,
        _g: Option<&str>,
        _tx: tokio::sync::mpsc::UnboundedSender<crate::bridge::sessions::WsSend>,
    ) -> BridgeResult<()> {
        Ok(())
    }
}

#[tokio::test(flavor = "current_thread")]
async fn broker_default_local_methods_and_bin_publish_op() {
    let bb = BareBroker;
    assert_eq!(bb.publish_local("t", &BusPayload::Bytes(vec![1])), 0);
    assert_eq!(bb.kind(), "unknown");

    let b = crate::bridge::Bridge::new(
        std::sync::Arc::new(crate::bridge::InMemoryAccessor::new()),
        std::sync::Arc::new(crate::bridge::InMemoryKV::new()),
    );
    let _ = b
        .run_with(
            r#"(async () => {
      try { const n = await bus.publish("bin-topic", new Uint8Array([1,2,3])); json.ok({ n }); }
      catch (e) { json.ok({ err: String(e) }); }
    })()"#,
            crate::bridge::RequestInfo::default(),
        )
        .await
        .unwrap();
}
