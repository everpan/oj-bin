//! work_pool JS op 数据面直测：通过 RuntimePool + Deno.core.ops 驱动 op_work_new
//! 参数校验与 worker isolate 侧的 msg_take/reply/boundary 全分支，不依赖真实 worker 线程。

use super::*;
use crate::bridge::ReqState;
use std::sync::Arc;

use crate::bridge::runtime::{KillSwitch, RuntimePool, run_to_completion};
use crate::bridge::{Bridge, Extras, InMemoryKV, SchemaRegistry};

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

async fn run_js(bridge: &Bridge, src: &str) -> serde_json::Value {
    let pool = RuntimePool::new(bridge.stable(), false, Arc::new(KillSwitch::default()));
    let mut rt = pool.checkout().await.unwrap();
    run_to_completion(&mut rt, "work_op.js", src.to_string())
        .await
        .unwrap();
    let state = crate::bridge::runtime::op_state(&rt);
    let g = state.borrow();
    serde_json::from_slice(&g.borrow::<ReqState>().response.clone().unwrap()).unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn work_pool_new_worker_parameter_validation_before_spawn() {
    // 注入 WorkerManager（不 spawn，仅让 op_work_new 越过 plane 门禁进入参数校验）
    let mut stable = StableState::from_extras(
        Default::default(),
        Arc::new(InMemoryKV::new()),
        None,
        SchemaRegistry::new(),
        Extras::default(),
    );
    let limits = WorkLimits::from_cfg(
        &crate::config::WorkCfg {
            max_workers: 1,
            budget_ms: 100,
            max_message_bytes: 1024,
            max_slab_bytes: 4096,
            idle_ttl_secs: 1,
        },
        None,
    );
    Arc::get_mut(&mut stable).unwrap().work = Some(WorkerManager::new(Arc::new(bridge), limits));
    let pool = RuntimePool::new(stable, false, Arc::new(KillSwitch::default()));
    let mut rt = pool.checkout().await.unwrap();
    let src = r#"
        const ops = Deno.core.ops;
        const tryNew = (spec, opts) => {
            try { ops.op_work_new(spec, opts); return "ok"; }
            catch (e) { return String(e.message ?? e); }
        };
        json.ok({
            heapStr: tryNew("w.js", {heapLimitBytes: "big"}),
            heapNeg: tryNew("w.js", {heapLimitBytes: -1}),
            heapLow: tryNew("w.js", {heapLimitBytes: 1024}),
            budgetStr: tryNew("w.js", {budgetMs: "bad"}),
            budgetNeg: tryNew("w.js", {budgetMs: -5}),
            budgetOther: tryNew("w.js", {budgetMs: true}),
            entryMissing: tryNew("/no/such/worker.js", {}),
        });
        "#;
    run_to_completion(&mut rt, "work_new.js", src.to_string())
        .await
        .unwrap();
    let state = crate::bridge::runtime::op_state(&rt);
    let out: serde_json::Value = serde_json::from_slice(
        &state
            .borrow()
            .borrow::<ReqState>()
            .response
            .clone()
            .unwrap(),
    )
    .unwrap();
    let d = &out["data"];
    assert!(
        d["heapStr"].as_str().unwrap().contains("must be a number"),
        "heapStr={}",
        d["heapStr"]
    );
    assert!(
        d["heapNeg"]
            .as_str()
            .unwrap()
            .contains("non-negative integer")
    );
    assert!(
        d["heapLow"]
            .as_str()
            .unwrap()
            .contains("below minimum (32MiB)")
    );
    assert!(
        d["budgetStr"]
            .as_str()
            .unwrap()
            .contains("must be a number"),
        "budgetStr={}",
        d["budgetStr"]
    );
    assert!(
        d["budgetNeg"]
            .as_str()
            .unwrap()
            .contains("non-negative integer")
    );
    assert!(
        d["budgetOther"]
            .as_str()
            .unwrap()
            .contains("must be a number")
    );
    assert!(
        d["entryMissing"]
            .as_str()
            .unwrap()
            .contains("directory anchor"),
        "entryMissing={}",
        d["entryMissing"]
    );
    // 注入 ReqState.base_dir 锚 → 越过 module_base_dir，进入 resolve_worker_entry → EntryNotFound
    {
        let state = crate::bridge::runtime::op_state(&rt);
        state.borrow_mut().borrow_mut::<ReqState>().base_dir = Some(std::env::temp_dir());
    }
    let src2 = r#"json.ok((() => { try { Deno.core.ops.op_work_new("no-such-worker-file-xyz", {}); return "ok"; } catch (e) { return String(e.message ?? e); } })());"#;
    run_to_completion(&mut rt, "work_new2.js", src2.to_string())
        .await
        .unwrap();
    let state = crate::bridge::runtime::op_state(&rt);
    let out2: serde_json::Value = serde_json::from_slice(
        &state
            .borrow()
            .borrow::<ReqState>()
            .response
            .clone()
            .unwrap(),
    )
    .unwrap();
    assert!(
        out2["data"].as_str().unwrap().contains("cannot resolve"),
        "entryMissing2={}",
        out2["data"]
    );

    // 未配置 plane 场景独立测
    let b = bridge();
    let out = run_js(
        &b,
        r#"json.ok((() => { try { Deno.core.ops.op_work_new("w.js", {}); return "ok"; } catch (e) { return String(e.message ?? e); } })());"#,
    )
    .await;
    assert!(
        out["data"]
            .as_str()
            .unwrap()
            .contains("worker plane not configured")
    );
}

#[tokio::test(flavor = "current_thread")]
async fn work_pool_worker_isolate_ops_full_data_plane() {
    let b = bridge();
    // 注入 WorkerRt 到即将 checkout 的 runtime：手工构造一个 runtime 便于直接设置 OpState
    let pool = RuntimePool::new(b.stable(), false, Arc::new(KillSwitch::default()));
    let mut rt = pool.checkout().await.unwrap();
    let slab = Arc::new(WorkSlab::with_cap(1024));
    let recv = Arc::new(RecvBuffer::with_cap(1024));
    {
        let state = crate::bridge::runtime::op_state(&rt);
        state.borrow_mut().put(WorkerRt {
            slab: slab.clone(),
            recv: recv.clone(),
            inbox: HashMap::new(),
            replied: std::collections::HashSet::new(),
            cur_seq: None,
            max_message_bytes: 128,
            base_dir: std::env::temp_dir(),
        });
    }
    let seq = slab
        .post(&WorkPayload {
            json: serde_json::json!(0),
            bytes: None,
        })
        .unwrap();
    {
        let state = crate::bridge::runtime::op_state(&rt);
        state.borrow_mut().borrow_mut::<WorkerRt>().inbox.insert(
            seq,
            WorkPayload {
                json: serde_json::json!({"in": 1}),
                bytes: Some(vec![9, 8]),
            },
        );
    }
    let src = format!(
        r#"
        const ops = Deno.core.ops;
        const taken = ops.op_worker_msg_take(-1);
        const missing = ops.op_worker_msg_take(9999);
        const ok = ops.op_worker_msg_take({seq});
        const big = ops.op_work_reply({seq}, "x".repeat(200), new Uint8Array([]));
        const big2 = ops.op_work_reply({seq}, "y".repeat(200), new Uint8Array([]));
        const stream = ops.op_work_reply({seq}, {{stream: 2}}, new Uint8Array([]));
        ops.op_work_done_boundary("late-error");
        json.ok({{
            taken, missing, ok,
            takenBytes: ok.bytes ? Array.from(ok.bytes) : null,
            big, big2, stream,
        }});
        "#
    );
    run_to_completion(&mut rt, "work_isolate.js", src)
        .await
        .unwrap();
    let state = crate::bridge::runtime::op_state(&rt);
    let out: serde_json::Value = serde_json::from_slice(
        &state
            .borrow()
            .borrow::<ReqState>()
            .response
            .clone()
            .unwrap(),
    )
    .unwrap();
    let d = &out["data"];
    assert!(!d["taken"]["ok"].as_bool().unwrap());
    assert!(
        d["taken"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("non-negative")
    );
    assert!(!d["missing"]["ok"].as_bool().unwrap());
    assert!(
        d["missing"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not pending")
    );
    assert_eq!(d["ok"]["message"], serde_json::json!({"in": 1}));
    assert_eq!(d["takenBytes"], serde_json::json!([9, 8]));
    assert!(d["big"]["ok"].as_bool().unwrap(), "首条超限 ack 仍 ok");
    assert_eq!(
        slab.take(seq).unwrap().unwrap_err().kind,
        ErrorKind::Overweight
    );
    assert!(!d["big2"]["ok"].as_bool().unwrap());
    assert!(
        d["big2"]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("overweight")
    );
    assert!(d["stream"]["ok"].as_bool().unwrap());
    assert_eq!(recv.take().unwrap().json, serde_json::json!({"stream": 2}));
}

#[tokio::test(flavor = "current_thread")]
async fn work_pool_boundary_handler_fallback_and_replied_prune() {
    let b = bridge();
    let pool = RuntimePool::new(b.stable(), false, Arc::new(KillSwitch::default()));
    let mut rt = pool.checkout().await.unwrap();
    let slab = Arc::new(WorkSlab::with_cap(1024));
    let recv = Arc::new(RecvBuffer::with_cap(1024));
    {
        let state = crate::bridge::runtime::op_state(&rt);
        state.borrow_mut().put(WorkerRt {
            slab: slab.clone(),
            recv,
            inbox: HashMap::new(),
            replied: std::collections::HashSet::new(),
            cur_seq: None,
            max_message_bytes: 128,
            base_dir: std::env::temp_dir(),
        });
    }
    let s1 = slab
        .post(&WorkPayload {
            json: serde_json::json!(0),
            bytes: None,
        })
        .unwrap();
    let s2 = slab
        .post(&WorkPayload {
            json: serde_json::json!(0),
            bytes: None,
        })
        .unwrap();
    let s3 = slab
        .post(&WorkPayload {
            json: serde_json::json!(0),
            bytes: None,
        })
        .unwrap();
    {
        let state = crate::bridge::runtime::op_state(&rt);
        let mut op_ref = state.borrow_mut();
        let w = op_ref.borrow_mut::<WorkerRt>();
        w.cur_seq = Some(s1);
    }
    // 在注入 cur_seq=s1 后运行：需要逐次设置，改为三段脚本
    run_to_completion(
        &mut rt,
        "b1.js",
        "Deno.core.ops.op_work_done_boundary('boom'); json.ok(1);".into(),
    )
    .await
    .unwrap();
    assert_eq!(slab.take(s1).unwrap().unwrap_err().message, "boom");
    {
        let state = crate::bridge::runtime::op_state(&rt);
        let mut op_ref = state.borrow_mut();
        let w = op_ref.borrow_mut::<WorkerRt>();
        w.cur_seq = Some(s2);
    }
    run_to_completion(
        &mut rt,
        "b2.js",
        "Deno.core.ops.op_work_done_boundary(null); json.ok(1);".into(),
    )
    .await
    .unwrap();
    assert_eq!(
        slab.take(s2).unwrap().unwrap_err().message,
        "worker handler returned without postMessage"
    );
    {
        let state = crate::bridge::runtime::op_state(&rt);
        let mut op_ref = state.borrow_mut();
        let w = op_ref.borrow_mut::<WorkerRt>();
        w.cur_seq = Some(s3);
        w.replied.insert(s3);
    }
    run_to_completion(
        &mut rt,
        "b3.js",
        "Deno.core.ops.op_work_done_boundary('late'); json.ok(1);".to_string(),
    )
    .await
    .unwrap();
    assert!(!slab.poll_done(s3), "已回包工单不被 boundary 覆写");
    slab.complete(
        s3,
        Ok(WorkPayload {
            json: serde_json::json!("ok"),
            bytes: None,
        }),
    );
    assert_eq!(slab.take(s3).unwrap().unwrap().json, "ok");
}

#[test]
fn work_pool_pure_taxonomy_and_slab_paths() {
    for (kind, name) in [
        (ErrorKind::Handler, "handler"),
        (ErrorKind::Budget, "budget"),
        (ErrorKind::Oom, "oom"),
        (ErrorKind::Crashed, "crashed"),
        (ErrorKind::Terminated, "terminated"),
        (ErrorKind::Overweight, "overweight"),
        (ErrorKind::Busy, "busy"),
    ] {
        assert_eq!(kind.as_str(), name);
    }
    let with_data = ErrorEnvelope {
        kind: ErrorKind::Handler,
        message: "oops".into(),
        data: Some(serde_json::json!({"k": 1})),
    };
    assert_eq!(with_data.to_js()["data"], serde_json::json!({"k": 1}));
    let no_data = ErrorEnvelope {
        kind: ErrorKind::Busy,
        message: "busy".into(),
        data: None,
    };
    assert!(no_data.to_js().get("data").is_none());
    assert_eq!(
        SpawnError::EntryNotFound("x.js".into()).to_string(),
        "worker entry not found: x.js"
    );
    assert_eq!(
        SpawnError::EntryCrashed("boom".into()).to_string(),
        "worker entry crashed: boom"
    );
    assert_eq!(SpawnError::Limit("full".into()).to_string(), "full");
    assert_eq!(PostError::Busy.to_string(), "worker busy");
    assert_eq!(PostError::Unknown.to_string(), "unknown worker");
    assert_eq!(
        PostError::Dead(no_data.clone()).to_string(),
        "worker dead: busy (busy)"
    );
    assert!(matches!(
        post_error_envelope(PostError::Busy),
        ErrorEnvelope {
            kind: ErrorKind::Busy,
            ..
        }
    ));
    assert!(matches!(
        post_error_envelope(PostError::Unknown),
        ErrorEnvelope {
            kind: ErrorKind::Crashed,
            ..
        }
    ));
    assert_eq!(
        post_error_envelope(PostError::Overweight(no_data.clone())),
        no_data
    );
    let limits = WorkLimits::from_cfg(
        &crate::config::WorkCfg {
            max_workers: 3,
            budget_ms: 250,
            max_message_bytes: 99,
            max_slab_bytes: 1000,
            idle_ttl_secs: 7,
        },
        Some(64),
    );
    assert_eq!(limits.max_workers, 3);
    assert_eq!(limits.budget, Duration::from_millis(250));
    assert_eq!(limits.max_message_bytes, 99);
    assert_eq!(limits.default_heap, Some(64));

    let slab = WorkSlab::with_cap(1000);
    let p = WorkPayload {
        json: serde_json::json!({"a": 1}),
        bytes: Some(vec![1, 2]),
    };
    let s1 = slab.post(&p).unwrap();
    let s2 = slab.post(&p).unwrap();
    assert!(slab.complete_if_pending(s1, Ok(p.clone())));
    assert!(!slab.complete_if_pending(s1, Err(env(ErrorKind::Crashed, "late"))));
    slab.broadcast_dead(env(ErrorKind::Terminated, "worker died"));
    assert!(slab.poll_done(s1));
    assert!(slab.poll_done(s2));
    let r2 = slab.take(s2).unwrap().unwrap_err();
    assert_eq!(r2.kind, ErrorKind::Terminated);
    assert!(slab.take(s1).unwrap().is_ok());
    assert_eq!(slab.in_flight_bytes(), 0);
    assert!(slab.take(9999).is_none());
    assert!(!slab.poll_done(9999));
    let s3 = slab.post(&p).unwrap();
    slab.mark_cancel(s3);
    slab.complete(s3, Ok(p));
    assert!(slab.take(s3).is_none());
    // payload_len 边界
    assert_eq!(
        payload_len(&WorkPayload {
            json: serde_json::json!(1),
            bytes: None
        }),
        1
    );
}
