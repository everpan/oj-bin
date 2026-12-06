use super::*;

/// 固定字节数的载荷：json 恒为 null（序列化 4 字节），bytes 精确 n 字节。
fn bin_payload(n: u64) -> WorkPayload {
    WorkPayload {
        json: serde_json::Value::Null,
        bytes: Some(vec![0u8; n as usize]),
    }
}

#[test]
fn post_over_budget_rejects() {
    // Given: cap=100 的 slab；When: post 200 字节载荷
    // Then: OverBudget{limit:100, got:≥200}，且零痕迹（记账归零、无 seq 残留）
    let slab = WorkSlab::with_cap(100);
    let err = slab.post(&bin_payload(200)).unwrap_err();
    assert_eq!(err.limit, 100);
    assert!(err.got >= 200, "got 应 ≥ 载荷字节，实际 {}", err.got);
    assert_eq!(slab.in_flight_bytes(), 0);
}

#[test]
fn slab_cap_rejects_inflight_accumulation() {
    // Given: cap=300，连 post 两条 200 字节且不 take
    // Then: 第一条成功入账，第二条 OverBudget；在账字节 = 第一条
    let slab = WorkSlab::with_cap(300);
    let first = slab.post(&bin_payload(200)).expect("第一条应在预算内入账");
    let err = slab.post(&bin_payload(200)).unwrap_err();
    assert_eq!(err.limit, 300);
    assert_eq!(slab.in_flight_bytes(), payload_len(&bin_payload(200)));
    // 第一条仍可正常 complete/take，不受第二条被拒影响。
    slab.complete(
        first,
        Ok(Reply {
            json: serde_json::Value::Null,
            bytes: None,
        }),
    );
    assert!(slab.poll_done(first));
}

#[test]
fn cancelled_entry_completion_is_noop() {
    // Given: post 50 字节后 mark_cancel
    // Then: 记账立即归零；迟到的 complete 不复活条目（take 返 None、poll_done 假、记账仍 0）
    let slab = WorkSlab::with_cap(1000);
    let seq = slab.post(&bin_payload(50)).unwrap();
    slab.mark_cancel(seq);
    assert_eq!(slab.in_flight_bytes(), 0);
    slab.complete(
        seq,
        Ok(Reply {
            json: serde_json::Value::Null,
            bytes: Some(vec![0u8; 50]),
        }),
    );
    assert_eq!(slab.in_flight_bytes(), 0);
    assert_eq!(slab.take(seq), None);
    assert!(!slab.poll_done(seq));
}

#[test]
fn complete_then_take_roundtrip() {
    // Given: post json+bytes 载荷，complete 同形 Ok 结果
    // Then: poll_done 置位；take 原样取回 json 与 bytes；取走后记账归零、条目消失
    let slab = WorkSlab::with_cap(4096);
    let p = WorkPayload {
        json: serde_json::json!({ "a": 1 }),
        bytes: Some(vec![7u8; 11]),
    };
    let seq = slab.post(&p).unwrap();
    assert!(!slab.poll_done(seq), "未 complete 前不应就绪");
    let want = Reply {
        json: serde_json::json!({ "ok": true }),
        bytes: Some(vec![1u8; 3]),
    };
    slab.complete(seq, Ok(want.clone()));
    assert!(slab.poll_done(seq));
    let got = slab
        .take(seq)
        .expect("结果应在")
        .expect("complete(Ok) → Ok");
    assert_eq!(got, want);
    assert_eq!(slab.in_flight_bytes(), 0);
    assert!(!slab.poll_done(seq), "take 后条目应消失");
}

#[test]
fn error_envelope_to_js_shape() {
    // spec §5.1 冻结形状：{error:true,kind,message,data?}，data=None 省键；
    // kind 七类字面量逐一冻结（Task 3 的 JS 信封依赖）。
    let e = ErrorEnvelope {
        kind: ErrorKind::Overweight,
        message: "too big".into(),
        data: None,
    };
    assert_eq!(
        e.to_js(),
        serde_json::json!({ "error": true, "kind": "overweight", "message": "too big" })
    );
    let e2 = ErrorEnvelope {
        kind: ErrorKind::Oom,
        message: "oom".into(),
        data: Some(serde_json::json!({ "seq": 1 })),
    };
    assert_eq!(
        e2.to_js(),
        serde_json::json!({ "error": true, "kind": "oom", "message": "oom", "data": { "seq": 1 } })
    );
    let want = [
        (ErrorKind::Handler, "handler"),
        (ErrorKind::Budget, "budget"),
        (ErrorKind::Oom, "oom"),
        (ErrorKind::Crashed, "crashed"),
        (ErrorKind::Terminated, "terminated"),
        (ErrorKind::Overweight, "overweight"),
        (ErrorKind::Busy, "busy"),
    ];
    for (k, s) in want {
        assert_eq!(k.as_str(), s);
    }
}

#[test]
fn recv_buffer_cap_and_close() {
    // Given: cap=100 的接收缓冲
    // Then: 超 cap 的 push 拒；入队 take 先进先出；close 后 take 恒 None、push 恒拒
    let buf = RecvBuffer::with_cap(100);
    assert!(buf.push(bin_payload(200)).is_err(), "超 cap 应拒");
    let r1 = Reply {
        json: serde_json::json!(1),
        bytes: None,
    };
    let r2 = Reply {
        json: serde_json::json!(2),
        bytes: None,
    };
    buf.push(r1).unwrap();
    buf.push(r2).unwrap();
    assert_eq!(buf.take().unwrap().json, serde_json::json!(1));
    assert_eq!(buf.take().unwrap().json, serde_json::json!(2));
    assert_eq!(buf.take(), None, "空缓冲 take 应 None");
    buf.close();
    assert_eq!(buf.take(), None, "close 后 take 恒 None");
    assert!(buf.push(bin_payload(1)).is_err(), "close 后 push 恒拒");
}
