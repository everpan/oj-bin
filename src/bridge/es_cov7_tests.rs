use super::*;
use crate::bridge::{Bridge, Extras, InMemoryKV, RequestInfo, SchemaRegistry};
use serde_json::Value;

struct ErrEs;
#[async_trait::async_trait]
impl EsBackend for ErrEs {
    async fn search(&self, _: &str, _: Value) -> crate::bridge::BridgeResult<Value> {
        Err("es-search-down".into())
    }
    async fn index_doc(&self, _: &str, _: &str, _: Value) -> crate::bridge::BridgeResult<Value> {
        Err("es-index-down".into())
    }
    async fn delete_doc(&self, _: &str, _: &str) -> crate::bridge::BridgeResult<Value> {
        Err("es-del-down".into())
    }
}

#[tokio::test(flavor = "current_thread")]
async fn es_index_and_del_validation_and_backend_err_branches() {
    let b = Bridge::with_dbs_and_loader(
        Default::default(),
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
        None,
        Extras {
            es: Some(Arc::new(ErrEs)),
            ..Default::default()
        },
    );
    let _ = b
        .run_with(
            r#"(async () => {
      const out = {};
      for (const [k, f] of Object.entries({
        badIdx: () => es.index("bad index!", "1", {}),
        badId: () => es.index("okidx", "bad id!", {}),
        okIdxErr: () => es.index("okidx", "1", {}),
        delBadId: () => es.del("okidx", "bad id!"),
        delErr: () => es.del("okidx", "1"),
      })) { try { await f(); out[k] = "ok"; } catch (e) { out[k] = String(e); } }
      json.ok(out);
    })()"#,
            RequestInfo::default(),
        )
        .await
        .unwrap();
}
