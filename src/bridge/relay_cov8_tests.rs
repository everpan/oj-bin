use super::*;

struct OkBroker;
#[async_trait::async_trait]
impl EventBroker for OkBroker {
    async fn publish(&self, _t: &str, _d: &BusPayload) -> crate::bridge::BridgeResult<usize> {
        Ok(1)
    }
    async fn subscribe(
        &self,
        _t: &str,
        _g: Option<&str>,
        _tx: tokio::sync::mpsc::UnboundedSender<WsSend>,
    ) -> crate::bridge::BridgeResult<()> {
        Ok(())
    }
}

#[tokio::test(flavor = "current_thread")]
async fn probe_ping_and_wait_error_paths() {
    let relay = Relay {
        inst: "boot01".to_string(),
        broker: std::sync::Arc::new(OkBroker),
    };
    let (_tx1, rx1) = tokio::sync::oneshot::channel();
    let p1 = Probe {
        nonce: "n1".to_string(),
        rx: rx1,
    };
    p1.ping(&relay).await.unwrap();

    let (tx2, rx2) = tokio::sync::oneshot::channel();
    drop(tx2);
    let p2 = Probe {
        nonce: "n2".to_string(),
        rx: rx2,
    };
    let e2 = p2
        .wait(&relay, std::time::Duration::from_millis(200))
        .await
        .unwrap_err();
    assert!(e2.contains("dropped"), "{e2}");

    let (_tx3, rx3) = tokio::sync::oneshot::channel();
    let p3 = Probe {
        nonce: "n3".to_string(),
        rx: rx3,
    };
    let e3 = p3
        .wait(&relay, std::time::Duration::ZERO)
        .await
        .unwrap_err();
    assert!(e3.contains("not received"), "{e3}");
}
