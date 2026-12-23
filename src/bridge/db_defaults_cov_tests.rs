use super::*;
use crate::bridge::handle_core::Owner;

struct DummyDA;

#[async_trait]
impl DataAccessor for DummyDA {
    async fn query_with_params(&self, _sql: &str, _p: &[Value]) -> BridgeResult<Vec<Row>> {
        Ok(vec![serde_json::json!({"x": 1})])
    }
    async fn exec_with_params(&self, _sql: &str, _p: &[Value]) -> BridgeResult<i64> {
        Ok(2)
    }
}

struct DummyTx;

#[async_trait]
impl TxSession for DummyTx {
    async fn query(&self, _sql: &str, _p: &[Value]) -> BridgeResult<Vec<Row>> {
        Ok(vec![])
    }
    async fn exec(&self, _sql: &str, _p: &[Value]) -> BridgeResult<i64> {
        Ok(0)
    }
    async fn commit(&self) -> BridgeResult<()> {
        Ok(())
    }
    async fn rollback(&self) -> BridgeResult<()> {
        Ok(())
    }
}

fn shared() -> PoolExecShared {
    PoolExecShared {
        owner: Owner {
            tenant: None,
            user: None,
            module: None,
            source: "test",
        },
        alias: "d1".to_string(),
        start: std::time::Instant::now(),
        cancel_requested: std::sync::atomic::AtomicBool::new(false),
        notify: Arc::new(tokio::sync::Notify::new()),
        cancel_token: None,
        done: std::sync::atomic::AtomicBool::new(false),
        events: std::sync::Mutex::new(Vec::new()),
        outcome: std::sync::Mutex::new(None),
        meter_final: std::sync::Mutex::new(None),
        query_ctx: std::sync::Mutex::new(None),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn data_accessor_and_tx_session_default_methods() {
    let da = DummyDA;
    assert_eq!(da.dialect(), Dialect::Sqlite);
    let _ = da.dialect_info();
    assert!(da.begin().await.is_err());
    assert_eq!(da.query("q").await.unwrap().len(), 1);
    assert_eq!(da.exec("e").await.unwrap(), 2);
    let mut meter = crate::bridge::db_quota::ByteMeter::new(
        None,
        crate::bridge::db_policy::OnExceed::default(),
    );
    let rows = da
        .query_with_params_metered("q", &[], &mut meter)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert!(da.stream_query("s", &[]).await.is_err());
    assert!(da.cancel(0).await.is_err());
    let sh = shared();
    assert_eq!(
        da.query_cancelable("q", &[], &mut meter, &sh)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(da.exec_cancelable("e", &[], &sh).await.unwrap(), 2);
    assert!(!da.server_cancel_on_abandon());

    let tx = DummyTx;
    assert!(tx.cancel(1).await.is_err());
    let _ = tx.dialect_info();

    let im = crate::bridge::InMemoryAccessor::new();
    if let Ok(tx) = im.begin().await {
        let _ = tx.query("select 1", &[]).await;
        let _ = tx.exec("select 1", &[]).await;
        let _ = tx.rollback().await;
        let _ = tx.commit().await;
    }
}
