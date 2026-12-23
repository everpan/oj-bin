use super::*;
use crate::bridge::runtime::{KillSwitch, RuntimePool};

#[tokio::test(flavor = "current_thread")]
async fn normalize_and_trace_err_and_take_tx_other_owner() {
    let b = crate::bridge::Bridge::new(
        Arc::new(crate::bridge::InMemoryAccessor::new()),
        Arc::new(crate::bridge::InMemoryKV::new()),
    );
    let pool = RuntimePool::new(b.stable(), false, Arc::new(KillSwitch::default()));
    let rt = pool.checkout().await.unwrap();
    let os = crate::bridge::runtime::op_state(&rt);
    let st_rc = os.clone();
    assert!(
        normalize_and_trace(
            &st_rc,
            PlaceholderStyle::Dollar,
            false,
            "d1",
            "SELECT ? + ?",
            &[serde_json::json!(1)]
        )
        .is_err()
    );
    assert!(
        normalize_and_trace(
            &st_rc,
            PlaceholderStyle::Dollar,
            false,
            "d1",
            "SELECT ? + ?",
            &[serde_json::json!(1), serde_json::json!(2)]
        )
        .is_ok()
    );

    struct T;
    #[async_trait]
    impl TxSession for T {
        async fn query(&self, _: &str, _: &[Value]) -> BridgeResult<Vec<Row>> {
            Ok(vec![])
        }
        async fn exec(&self, _: &str, _: &[Value]) -> BridgeResult<i64> {
            Ok(0)
        }
        async fn commit(&self) -> BridgeResult<()> {
            Ok(())
        }
        async fn rollback(&self) -> BridgeResult<()> {
            Ok(())
        }
    }
    {
        let mut g = st_rc.borrow_mut();
        let rs = g.borrow_mut::<crate::bridge::ReqState>();
        rs.tx = Some(Arc::new(ActiveTx {
            db: "other_db".into(),
            session: tokio::sync::Mutex::new(Box::new(T)),
            dialect_info: sqlite_dialect_info().clone(),
        }));
    }
    assert!(crate::bridge::db_tx::take_tx(&st_rc, "main_db").is_err());
    assert!(crate::bridge::db_tx::take_tx(&st_rc, "other_db").is_ok());
    assert!(crate::bridge::db_tx::take_tx(&st_rc, "other_db").is_err());
}
