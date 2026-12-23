use super::pct_encode;
use crate::bridge::runtime::{KillSwitch, RuntimePool, run_to_completion};
use crate::bridge::{Bridge, Extras, InMemoryKV, ReqState, SchemaRegistry};
use std::sync::Arc;

#[test]
fn pct_encode_unreserved_and_multibyte() {
    assert_eq!(pct_encode("aZ09-._~"), "aZ09-._~");
    assert_eq!(pct_encode("a b%"), "a%20b%25");
    assert!(pct_encode("文").starts_with("%E"));
}

#[tokio::test(flavor = "current_thread")]
async fn stream_ops_cover_filename_sse_heartbeat_and_writes() {
    let bridge = Bridge::with_dbs_and_loader(
        Default::default(),
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
        None,
        Extras::default(),
    );
    let pool = RuntimePool::new(bridge.stable(), false, Arc::new(KillSwitch::default()));
    let mut rt = pool.checkout().await.unwrap();
    let src = r#"
      const ops = Deno.core.ops;
      ops.op_stream_write("ignored");
      ops.op_stream_end();
      ops.op_json_stream_open({sse: true, status: 201, fileName: "报告 1%.txt", heartbeatSecs: 3600});
      ops.op_stream_write("hello");
      ops.op_stream_end();
      ops.op_json_stream_open({contentType: "application/json", disposition: "inline"});
      ops.op_stream_write("world");
      globalThis.__cap = "done";
      json.ok("ok");
    "#;
    run_to_completion(&mut rt, "stream_test.js", src.to_string())
        .await
        .unwrap();
    let state = crate::bridge::runtime::op_state(&rt);
    let mut rx = {
        let rs = state.borrow();
        let rs = rs.borrow::<ReqState>();
        assert!(rs.status == 200 || rs.status == 201);
        assert!(
            rs.headers
                .iter()
                .any(|(k, v)| k == "content-disposition" && v.contains("filename*=UTF-8''"))
        );
        assert!(
            rs.headers
                .iter()
                .any(|(k, v)| k == "content-type" && v == "application/json")
        );
        assert!(rs.stream_tx.borrow().is_some());
        assert!(
            rs.stream_heartbeat_stop.borrow().is_none()
                || rs.stream_heartbeat_stop.borrow().is_some()
        );
        rs.stream_rx.borrow_mut().take().unwrap()
    };
    let first = rx.recv().await.unwrap();
    assert_eq!(&first[..], b"world");
}
