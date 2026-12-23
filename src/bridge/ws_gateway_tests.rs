//! ws.* / sess.bin / roomState / frame-close op 全链单测：通过真实 JS 全局与
//! `Deno.core.ops` 驱动 `ws.rs` 的每个 op 分支，不依赖真实 WebSocket 服务。

use std::sync::Arc;

use serde_json::{Value, json};

use super::runtime::{KillSwitch, RuntimePool, run_to_completion};
use super::{Bridge, Extras, InMemoryKV, ReqState, SchemaRegistry, WsSend};

async fn run_js(bridge: &Bridge, src: &str, ws_ctx: bool) -> Value {
    let pool = RuntimePool::new(bridge.stable(), false, Arc::new(KillSwitch::default()));
    let mut rt = pool.checkout().await.unwrap();
    let bus_tx = if ws_ctx {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<WsSend>();
        Some(tx)
    } else {
        None
    };
    {
        let state = super::runtime::op_state(&rt);
        state.borrow_mut().borrow_mut::<ReqState>().req.bus_tx = bus_tx;
    }
    run_to_completion(&mut rt, "ws_gateway.js", src.to_string())
        .await
        .unwrap();
    let state = super::runtime::op_state(&rt);
    let g = state.borrow();
    let req = g.borrow::<ReqState>();
    json!({
        "response": req.response.as_ref().map(|b| serde_json::from_slice::<Value>(b).unwrap()),
        "ws_sends": req.ws_sends.iter().map(|s| match s {
            WsSend::Text(t) => json!({"text": t}),
            WsSend::Binary(b) => json!({"binary": b}),
            WsSend::Close(c, r) => json!({"close": [c, r]}),
        }).collect::<Vec<_>>(),
        "ws_close": req.ws_close,
        "ws_sess": req.ws_sess,
    })
}

fn bridge() -> Bridge {
    Bridge::with_dbs_and_loader(
        Default::default(),
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
        None,
        Extras::default(),
    )
}

#[tokio::test(flavor = "current_thread")]
async fn ws_gateway_room_ops_and_binary_state_roundtrip() {
    let b = bridge();
    let out = run_js(
        &b,
        r#"
        globalThis.__ws_conn = 73001;
        const ops = Deno.core.ops;
        ops.op_ws_join("ws-gw-room", 73001);
        ws.join("ws-gw-room");
        const size1 = ws.roomSize("ws-gw-room");
        const n1 = ws.broadcast("ws-gw-room", "hello");
        const n2 = ws.broadcast("ws-gw-room", new Uint8Array([7, 8]));
        const n3 = ops.op_ws_broadcast("ws-gw-room", "from-http", 0);
        const n4 = ops.op_ws_broadcast_bin("ws-gw-room", new Uint8Array([9]), 0);
        ops.op_ws_bin_set("k", new Uint8Array([1, 2]), 73001);
        const binGot = Array.from(Deno.core.ops.op_ws_bin_get("k", 73001) ?? []);
        const binMissing = Deno.core.ops.op_ws_bin_get("nope", 73001);
        ws.roomStateSet("ws-gw-rs", "conn", new Uint8Array([3, 4]));
        const rsGot = Array.from(ws.roomStateGet("ws-gw-rs", "conn") ?? []);
        const rsDel1 = ws.roomStateDel("ws-gw-rs", "conn");
        const rsDel2 = ws.roomStateDel("ws-gw-rs", "conn");
        const left = ws.leave("ws-gw-room");
        json.ok({ size1, n1, n2, n3, n4, binGot, binMissing, rsGot, rsDel1, rsDel2, left, sizeEnd: ws.roomSize("ws-gw-room") });
        "#,
        true,
    )
    .await;
    let d = &out["response"]["data"];
    assert_eq!(d["size1"], 1);
    assert_eq!(d["n1"], 0, "房间只有自己，扇出 0");
    assert_eq!(d["n2"], 0);
    assert_eq!(d["n3"], 0);
    assert_eq!(d["n4"], 0);
    assert_eq!(d["binGot"], json!([1, 2]));
    assert!(d["binMissing"].is_null());
    assert_eq!(d["rsGot"], json!([3, 4]));
    assert_eq!(d["rsDel1"], true);
    assert_eq!(d["rsDel2"], false);
    assert!(d["left"].is_null(), "ws.leave 返回 void");
    assert_eq!(d["sizeEnd"], 0);
}

#[tokio::test(flavor = "current_thread")]
async fn ws_gateway_conn_checked_and_oversize_state_errors() {
    let b = bridge();
    let out = run_js(
        &b,
        r#"
        const ops = Deno.core.ops;
        const errs = [];
        const tryOp = (name, fn) => { try { fn(); errs.push(name + ":ok"); } catch (e) { errs.push(name + ":" + String(e.message ?? e)); } };
        tryOp("join_outside", () => ws.join("r"));
        tryOp("leave_outside", () => ws.leave("r"));
        tryOp("bin_set_outside", () => ops.op_ws_bin_set("k", new Uint8Array([1]), 0));
        tryOp("bin_get_outside", () => ops.op_ws_bin_get("k", 0));
        globalThis.__ws_conn = 73002;
        tryOp("join_zero", () => ops.op_ws_join("r", 0));
        tryOp("leave_zero", () => ops.op_ws_leave("r", 0));
        tryOp("bin_set_zero", () => ops.op_ws_bin_set("k", new Uint8Array([1]), 0));
        tryOp("bin_get_zero", () => ops.op_ws_bin_get("k", 0));
        const big = new Uint8Array(1024 * 1024 + 1);
        tryOp("bin_set_big", () => ops.op_ws_bin_set("k", big, 73002));
        tryOp("room_state_big", () => ws.roomStateSet("r", "k", big));
        json.ok(errs);
        "#,
        true,
    )
    .await;
    let errs = out["response"]["data"].as_array().unwrap();
    assert_eq!(errs.len(), 10);
    assert!(
        errs.iter().all(|e| !e.as_str().unwrap().ends_with(":ok")),
        "{errs:?}"
    );
    assert!(
        errs[0]
            .as_str()
            .unwrap()
            .contains("only inside a ws handler")
    );
    assert!(errs[4].as_str().unwrap().contains("invalid connection id"));
    assert!(errs[8].as_str().unwrap().contains("bytes cap"));
    assert!(errs[9].as_str().unwrap().contains("bytes cap"));
}

#[tokio::test(flavor = "current_thread")]
async fn ws_gateway_send_close_and_sess_set_collect_frame_state() {
    let b = bridge();
    let out = run_js(
        &b,
        r#"
        const ops = Deno.core.ops;
        ws.send("text-frame");
        ws.send(new Uint8Array([11, 12]));
        ops.op_ws_sess_set({ user: "u1", n: 3 });
        let badCode = "ok";
        try { ws.close(1001, "going away"); } catch (e) { badCode = String(e.message ?? e); }
        let longReason = "ok";
        try { ws.close(4001, "x".repeat(124)); } catch (e) { longReason = String(e.message ?? e); }
        ws.close(4002, "app-bye");
        json.ok({ badCode, longReason });
        "#,
        false,
    )
    .await;
    assert_eq!(out["ws_sends"].as_array().unwrap().len(), 2);
    assert_eq!(out["ws_sends"][0], json!({"text": "text-frame"}));
    assert_eq!(out["ws_sends"][1], json!({"binary": [11, 12]}));
    assert_eq!(out["ws_sess"], json!({"user": "u1", "n": 3}));
    assert_eq!(out["ws_close"], json!([4002, "app-bye"]));
    let d = &out["response"]["data"];
    assert!(d["badCode"].as_str().unwrap().contains("not allowed"));
    assert!(d["longReason"].as_str().unwrap().contains("123 bytes"));
}

#[tokio::test(flavor = "current_thread")]
async fn ws_gateway_close_default_and_relay_paths() {
    let b = bridge();
    let out = run_js(
        &b,
        r#"
        const ops = Deno.core.ops;
        ws.close();
        ws.broadcast("ws-gw-relay", "text");
        ws.broadcast("ws-gw-relay", new Uint8Array([1]));
        json.ok("done");
        "#,
        false,
    )
    .await;
    assert_eq!(out["ws_close"], json!([1000, ""]));
    assert_eq!(out["response"]["data"], "done");
}
