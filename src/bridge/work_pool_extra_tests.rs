use super::*;
use crate::bridge::{InMemoryAccessor, InMemoryKV};

fn limits(budget_ms: u64, idle_ms: u64, max_msg: u64) -> WorkLimits {
    WorkLimits {
        max_workers: 1,
        budget: Duration::from_millis(budget_ms),
        max_message_bytes: max_msg,
        max_slab_bytes: 1 << 20,
        idle_ttl: Duration::from_millis(idle_ms),
        default_heap: None,
    }
}

fn make_bridge_m() -> BridgeMake {
    Arc::new(|| {
        Bridge::new(
            Arc::new(InMemoryAccessor::new()),
            Arc::new(InMemoryKV::new()),
        )
    })
}

fn entry_file(tag: &str, body: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("oj-wp-extra-{}-{}", std::process::id(), tag));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("entry.ts");
    std::fs::write(&p, body).unwrap();
    p
}

#[test]
fn slab_and_recv_buffer_terminal_and_cancel_paths() {
    let slab = WorkSlab::with_cap(1000);
    assert!(!slab.complete_if_pending(
        999,
        Ok(WorkPayload {
            json: serde_json::json!(1),
            bytes: None
        })
    ));

    let s1 = slab
        .post(&WorkPayload {
            json: serde_json::json!({"a": 1}),
            bytes: Some(vec![1; 20]),
        })
        .unwrap();
    assert_eq!(
        slab.in_flight_bytes(),
        20 + serde_json::to_vec(&serde_json::json!({"a": 1}))
            .unwrap()
            .len() as u64
    );
    // 取消后 complete_if_pending 收殓残骸并释放记账（line 211-214）
    slab.mark_cancel(s1);
    assert_eq!(slab.in_flight_bytes(), 0);
    assert!(slab.complete_if_pending(
        s1,
        Ok(WorkPayload {
            json: serde_json::json!(2),
            bytes: None
        })
    ));
    assert!(slab.take(s1).is_none());
    // 已取消槽位走 complete 收殓
    let s2 = slab
        .post(&WorkPayload {
            json: serde_json::json!(null),
            bytes: None,
        })
        .unwrap();
    slab.mark_cancel(s2);
    slab.complete(
        s2,
        Ok(WorkPayload {
            json: serde_json::json!(3),
            bytes: None,
        }),
    );
    assert!(slab.take(s2).is_none());
    // 已有结果时 complete_if_pending 返回 false 不覆写
    let s3 = slab
        .post(&WorkPayload {
            json: serde_json::json!(null),
            bytes: None,
        })
        .unwrap();
    slab.complete(
        s3,
        Ok(WorkPayload {
            json: serde_json::json!(4),
            bytes: None,
        }),
    );
    assert!(!slab.complete_if_pending(
        s3,
        Ok(WorkPayload {
            json: serde_json::json!(5),
            bytes: None
        })
    ));
    // 未完成时 take 返回 None 且保留槽位；随后 complete 再 take 成功
    assert!(slab.take(s3).is_some()); // 注意 s3 已有结果 -> 取走
    let s4 = slab
        .post(&WorkPayload {
            json: serde_json::json!(null),
            bytes: None,
        })
        .unwrap();
    assert!(slab.take(s4).is_none());
    slab.complete(
        s4,
        Err(ErrorEnvelope {
            kind: ErrorKind::Handler,
            message: "h".into(),
            data: Some(serde_json::json!(1)),
        }),
    );
    assert!(slab.take(s4).unwrap().is_err());

    // broadcast_dead 只覆盖未完成条目
    let s5 = slab
        .post(&WorkPayload {
            json: serde_json::json!(null),
            bytes: None,
        })
        .unwrap();
    let s6 = slab
        .post(&WorkPayload {
            json: serde_json::json!(null),
            bytes: None,
        })
        .unwrap();
    slab.complete(
        s6,
        Ok(WorkPayload {
            json: serde_json::json!("done"),
            bytes: None,
        }),
    );
    slab.broadcast_dead(ErrorEnvelope {
        kind: ErrorKind::Crashed,
        message: "dead".into(),
        data: None,
    });
    assert_eq!(
        slab.take(s6).unwrap().unwrap().json,
        serde_json::json!("done")
    );
    assert!(slab.take(s5).unwrap().is_err());

    // RecvBuffer: push/take/overbudget/close
    let rb = RecvBuffer::with_cap(40);
    assert!(!rb.is_closed());
    assert!(rb.take().is_none());
    let big = WorkPayload {
        json: serde_json::Value::Null,
        bytes: Some(vec![0u8; 100]),
    };
    assert!(rb.push(big).is_err());
    let small = WorkPayload {
        json: serde_json::json!(1),
        bytes: None,
    };
    rb.push(small.clone()).unwrap();
    assert_eq!(rb.take().unwrap(), small);
    rb.push(small.clone()).unwrap();
    rb.close();
    assert!(rb.is_closed());
    assert!(rb.take().is_none(), "closed 后 take 返回 None");
    assert!(rb.push(small).is_err(), "closed 后 push 拒绝");
}

#[tokio::test(flavor = "current_thread")]
async fn worker_manager_spawn_gates_heap_cap_and_sweep() {
    let mgr = WorkerManager::new(make_bridge_m(), limits(5000, 60_000, 1 << 20));
    let missing = PathBuf::from("/tmp/definitely-not-exists-oj-worker-xyz.ts");
    assert!(matches!(
        mgr.spawn(&missing, None),
        Err(SpawnError::EntryNotFound(_))
    ));

    // 装载期 throw -> EntryCrashed + mark_spawn_failed
    let bad_entry = entry_file("bad", "throw new Error('boom during entry eval');");
    {
        let _g = crate::bridge::transpile::TRANSPILE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let r = mgr.spawn(&bad_entry, None);
        assert!(
            matches!(r, Err(SpawnError::EntryCrashed(_))),
            "{:?}",
            r.err()
        );
    }

    // 正常 worker + max_workers=1 占满名额 + heap 50% 闸 + post unknown + sweep_idle
    let ok_entry = entry_file("ok", "onmessage = (e) => { postMessage({ ok: true }); };");
    let id = {
        let _g = crate::bridge::transpile::TRANSPILE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        mgr.spawn(&ok_entry, Some(32 * 1024 * 1024))
            .expect("spawn ok")
    };
    assert_eq!(mgr.live(), 1);
    assert!(!mgr.is_dead(id));
    assert!(matches!(
        mgr.spawn(&ok_entry, None),
        Err(SpawnError::Limit(_))
    ));

    // unknown post / recv
    assert!(matches!(
        mgr.post(
            999_999,
            WorkPayload {
                json: serde_json::json!(1),
                bytes: None
            },
            None
        ),
        Err(PostError::Unknown)
    ));
    assert!(matches!(mgr.recv(999_999), Err(PostError::Unknown)));

    // heap 32MiB -> 50% = 16MiB 消息上限（post 在进 V8 前拦截）：发 20MiB 字符串触发 msg_cap Overweight
    let big_str = "x".repeat(20 * 1024 * 1024);
    assert!(matches!(
        mgr.post(
            id,
            WorkPayload {
                json: serde_json::Value::String(big_str),
                bytes: None
            },
            None
        ),
        Err(PostError::Overweight(_))
    ));

    // 正常往返一条（覆盖运行期基本路径）
    let t = mgr
        .post(
            id,
            WorkPayload {
                json: serde_json::json!({"ping": 1}),
                bytes: None,
            },
            None,
        )
        .expect("post ok");
    let got = tokio::time::timeout(Duration::from_secs(5), t.result())
        .await
        .expect("reply timeout")
        .expect("reply ok");
    assert_eq!(got.json, serde_json::json!({"ok": true}));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while mgr.busy(id) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!mgr.busy(id));

    // sweep_idle: idle_ttl 设 0 重新建一个 mgr 触发 terminate_core
    let mgr2 = WorkerManager::new(make_bridge_m(), limits(5000, 0, 1 << 20));
    let id2 = {
        let _g = crate::bridge::transpile::TRANSPILE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        mgr2.spawn(&ok_entry, None).expect("spawn2")
    };
    mgr2.sweep_idle();
    assert!(mgr2.is_dead(id2), "sweep_idle should terminate idle worker");
    assert!(matches!(
        mgr2.post(
            id2,
            WorkPayload {
                json: serde_json::json!(1),
                bytes: None
            },
            None
        ),
        Err(PostError::Dead(_))
    ));
    assert!(matches!(mgr2.recv(id2), Err(PostError::Dead(_))));
    mgr2.terminate(999_999);
    mgr2.terminate(id2); // 幂等 double terminate
    mgr2.shutdown_join();

    mgr.terminate(id);
    mgr.shutdown_join();
}
