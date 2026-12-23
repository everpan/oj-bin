use super::*;
use crate::bridge::BridgeResult;
use async_trait::async_trait;

struct ProbeDA {
    mode: u32,
}

#[async_trait]
impl DataAccessor for ProbeDA {
    async fn query_with_params(&self, _sql: &str, _p: &[Value]) -> BridgeResult<Vec<Value>> {
        match self.mode {
            0 => Ok(vec![serde_json::json!({"v": "8.0.1"})]),
            1 => Ok(vec![serde_json::json!(["9.2.0"])]),
            2 => Ok(vec![serde_json::json!({"n": 123})]),
            3 => Ok(vec![]),
            4 => Err("probe-fail".into()),
            _ => {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                Ok(vec![])
            }
        }
    }
    async fn exec_with_params(&self, _sql: &str, _p: &[Value]) -> BridgeResult<i64> {
        Ok(1)
    }
}

fn mk_entry(owner: Option<&str>, da: Arc<dyn DataAccessor>) -> ClientDbEntry {
    ClientDbEntry {
        accessor: da,
        dsn_redacted: "sqlite:///tmp/x.db".into(),
        dialect: "sqlite".into(),
        registered_by: owner.map(|s| s.to_string()),
        registered_at_ms: 123,
        server_version: Some("3.40".into()),
        probed_at_ms: 124,
        queries: AtomicU64::new(0),
        last_error: Mutex::new(None),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn probe_version_with_all_shapes_and_dialects() {
    let d = std::time::Duration::from_millis(50);
    let da0: Arc<dyn DataAccessor> = Arc::new(ProbeDA { mode: 0 });
    assert!(probe_version_with(&da0, "oracle", d).await.is_none());
    assert!(probe_version_with(&da0, "mysql", d).await.unwrap().0 == "8.0.1");
    assert!(probe_version_with(&da0, "postgres", d).await.is_some());
    assert!(probe_version_with(&da0, "sqlite", d).await.is_some());
    let da1: Arc<dyn DataAccessor> = Arc::new(ProbeDA { mode: 1 });
    assert_eq!(
        probe_version_with(&da1, "mysql", d).await.unwrap().0,
        "9.2.0"
    );
    for m in [2u32, 3, 4] {
        let da: Arc<dyn DataAccessor> = Arc::new(ProbeDA { mode: m });
        assert!(probe_version_with(&da, "mysql", d).await.is_none());
    }
    let da5: Arc<dyn DataAccessor> = Arc::new(ProbeDA { mode: 5 });
    assert!(
        probe_version_with(&da5, "mysql", std::time::Duration::from_millis(20))
            .await
            .is_none()
    );
    assert!(probe_version(&da0, "sqlite").await.is_some());
}

#[test]
fn client_db_registry_caps_lockout_epochs_and_entries() {
    let reg = ClientDbRegistry::with_caps(2, 1, 1);
    assert_eq!(reg.cap(), 2);
    assert!(reg.is_empty());
    assert_eq!(reg.len(), 0);
    assert_eq!(reg.epoch_of("a"), 0);

    let p1 = reg.try_acquire_stream().unwrap();
    assert!(reg.try_acquire_stream().is_err());
    drop(p1);
    assert!(reg.try_acquire_stream().is_ok());

    assert!(reg.dial_allowed("u1").is_ok());
    for _ in 0..7 {
        assert!(!reg.note_dial("u1", false));
    }
    assert!(reg.note_dial("u1", false));
    assert!(reg.dial_allowed("u1").is_err());
    assert!(!reg.note_dial("u1", true));
    assert!(reg.dial_allowed("u1").is_ok());
    assert!(!reg.note_dial("u2", true));

    let da: Arc<dyn DataAccessor> = Arc::new(ProbeDA { mode: 0 });
    reg.register("a", mk_entry(Some("alice"), da.clone()))
        .unwrap();
    assert_eq!(reg.epoch_of("a"), 1);
    assert!(reg.contains("a"));
    assert!(!reg.contains("b"));
    assert!(reg.get("a").is_some());
    assert!(reg.get("zz").is_none());
    assert!(reg.accessor_and_count("a").is_some());
    assert!(reg.accessor_and_count("zz").is_none());
    assert_eq!(reg.names(), vec!["a".to_string()]);
    let e = reg.get("a").unwrap();
    assert_eq!(e.summary("a")["alias"], "a");

    assert!(
        reg.register("a", mk_entry(Some("alice"), da.clone()))
            .is_err()
    );
    assert!(
        reg.register("b", mk_entry(Some("alice"), da.clone()))
            .is_err()
    );

    let reg2 = ClientDbRegistry::with_caps(2, 5, 1);
    reg2.register("a", mk_entry(Some("o"), da.clone())).unwrap();
    reg2.register("b", mk_entry(Some("o"), da.clone())).unwrap();
    assert!(reg2.register("c", mk_entry(Some("o"), da.clone())).is_err());

    assert!(
        reg.re_register("zz", mk_entry(Some("alice"), da.clone()))
            .is_err()
    );
    reg.re_register("a", mk_entry(Some("alice"), da.clone()))
        .unwrap();
    assert_eq!(reg.epoch_of("a"), 2);

    assert!(reg.remove("a"));
    assert!(!reg.remove("a"));
    assert!(reg.is_empty() && reg.epoch_of("a") == 3);

    assert!(valid_client_alias("good-alias"));
    assert!(!valid_client_alias(""));
    assert!(!valid_client_alias("default"));
    assert!(!valid_client_alias("a\0b"));
    assert!(!valid_client_alias("a\u{1}"));
    assert!(!valid_client_alias(&"x".repeat(129)));
}
