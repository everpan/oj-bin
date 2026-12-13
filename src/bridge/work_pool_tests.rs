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

// ===== 裁决 #3（T1 遗留）：seq 全局单调，跨 take/cancel 周期不复用 =====

#[test]
fn seq_monotonic_across_take_cancel_cycles() {
    // Given: slab 上 post→take 与 post→cancel 两个完整周期
    // Then: 每次新 post 的 seq 严格递增，绝不复用已消费/已取消的编号
    let slab = WorkSlab::with_cap(4096);
    let a = slab.post(&bin_payload(10)).unwrap();
    slab.complete(
        a,
        Ok(Reply {
            json: serde_json::Value::Null,
            bytes: None,
        }),
    );
    assert_eq!(slab.take(a).map(|r| r.is_ok()), Some(true), "take 消费条目");
    let b = slab.post(&bin_payload(10)).unwrap();
    assert!(b > a, "take 消费后 seq 不得复用（a={a}, b={b}）");
    let c = slab.post(&bin_payload(10)).unwrap();
    assert!(c > b, "seq 应持续递增（b={b}, c={c}）");
    slab.mark_cancel(c);
    let d = slab.post(&bin_payload(10)).unwrap();
    assert!(d > c, "cancel 释放坑位后 seq 不得复用（c={c}, d={d}）");
}

/// 裁决 #3 钉分支：take 未完成条目返 None 且条目原位保留（记账不减），
/// 随后 complete/take 仍成功——这是 PostFuture 轮询赖以成立的不变量。
#[test]
fn take_on_pending_keeps_slot_until_complete() {
    let slab = WorkSlab::with_cap(4096);
    let p = bin_payload(50);
    let seq = slab.post(&p).unwrap();
    assert_eq!(slab.take(seq), None, "未完成条目 take 应 None");
    assert_eq!(
        slab.in_flight_bytes(),
        payload_len(&p),
        "take-on-pending 不得清记账（条目原位保留）"
    );
    assert!(!slab.poll_done(seq));
    let want = Reply {
        json: serde_json::json!("late"),
        bytes: None,
    };
    slab.complete(seq, Ok(want.clone()));
    assert_eq!(
        slab.take(seq),
        Some(Ok(want)),
        "保留条目随后仍可 complete/take"
    );
    assert_eq!(slab.in_flight_bytes(), 0);
}

// ===== Task 2：WorkerManager + worker 线程 =====

use crate::bridge::{InMemoryAccessor, InMemoryKV};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::time::{Duration, Instant};

static ENTRY_SEQ: AtomicUsize = AtomicUsize::new(0);

/// 临时 entry 文件：temp_dir + 进程 id + 进程内原子计数（并行测试互不踩踏）。
fn write_entry(body: &str) -> PathBuf {
    let n = ENTRY_SEQ.fetch_add(1, AtomicOrdering::SeqCst);
    let dir = std::env::temp_dir().join(format!("oj-work-tests-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir worker test dir");
    let p = dir.join(format!("entry-{n}.ts"));
    std::fs::write(&p, body).expect("write entry");
    p
}

fn make_bridge() -> BridgeMake {
    Arc::new(|| {
        Bridge::new(
            Arc::new(InMemoryAccessor::new()),
            Arc::new(InMemoryKV::new()),
        )
    })
}

fn work_limits(budget_ms: u64, idle_ms: u64, max_msg: u64, max_workers: usize) -> WorkLimits {
    WorkLimits {
        max_workers,
        budget: Duration::from_millis(budget_ms),
        max_message_bytes: max_msg,
        max_slab_bytes: 8 * 1024 * 1024,
        idle_ttl: Duration::from_millis(idle_ms),
        default_heap: None,
    }
}

fn json_payload(v: serde_json::Value) -> WorkPayload {
    WorkPayload {
        json: v,
        bytes: None,
    }
}

/// 5s deadline 有界轮询（仓库纪律：禁固定 sleep 当同步）。
fn poll_until(cond: impl Fn() -> bool, what: &'static str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !cond() {
        assert!(Instant::now() < deadline, "timeout waiting: {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

const ECHO_ENTRY: &str = "onmessage = (e) => { postMessage({echo: e.message.x}); };";

/// spawn 统一走此 helper：持 `TRANSPILE_TEST_LOCK`（transpile.rs 的测试约定）。
/// worker 线程在装载期调 `cached_transpile` 会推**进程全局**转译计数器，不加锁
/// 会污染 `cache_hits_on_second_call_same_mtime` 的 delta 断言（锁中毒连锁炸同组）。
/// 只圈 spawn（装载同步完成后即释放）；dispatch/等待期不再转译，无需覆盖。
fn spawn_worker(mgr: &WorkerManager, entry: &Path) -> u64 {
    let _g = crate::bridge::transpile::TRANSPILE_TEST_LOCK
        .lock()
        .unwrap();
    mgr.spawn(entry, None).expect("worker spawn")
}

/// 统一 5s 上界（brief deadline 纪律，评审 R1）：结果不落定要 fail 而非挂死。
async fn within_5s<F: std::future::Future>(fut: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(5), fut)
        .await
        .expect("future did not settle within 5s")
}

#[tokio::test(flavor = "current_thread")]
async fn spawn_reply_roundtrip() {
    let mgr = WorkerManager::new(make_bridge(), work_limits(2000, 60_000, 1 << 20, 2));
    let entry = write_entry(ECHO_ENTRY);
    let id = spawn_worker(&mgr, &entry);
    let ticket = mgr
        .post(id, json_payload(serde_json::json!({ "x": 1 })), None)
        .expect("post");
    let reply = within_5s(ticket.result()).await.expect("reply");
    assert_eq!(reply.json, serde_json::json!({ "echo": 1 }));
    mgr.shutdown_join();
}

#[tokio::test(flavor = "current_thread")]
async fn post_twice_before_settle_is_busy() {
    let mgr = WorkerManager::new(make_bridge(), work_limits(2000, 60_000, 1 << 20, 2));
    // handler 先空转 150ms（await 0 微任务轮——运行时无 setTimeout，用墙钟自旋）再回，
    // 首条在途窗口足够容纳第二条 post。
    let entry = write_entry(
        "onmessage = async (e) => { const t0 = Date.now(); while (Date.now() - t0 < 150) { await 0; } postMessage({echo: e.message.x}); };",
    );
    let id = spawn_worker(&mgr, &entry);
    let t1 = mgr
        .post(id, json_payload(serde_json::json!({ "x": 1 })), None)
        .expect("first post");
    assert!(
        matches!(
            mgr.post(id, json_payload(serde_json::json!({ "x": 2 })), None),
            Err(PostError::Busy)
        ),
        "在途再 post 应 Busy"
    );
    let reply = within_5s(t1.result()).await.expect("first reply");
    assert_eq!(reply.json, serde_json::json!({ "echo": 1 }));
    mgr.shutdown_join();
}

#[tokio::test(flavor = "current_thread")]
async fn budget_kill_yields_kind_budget_and_frees_slot() {
    // max_workers=1：名额释放的证明 = 看门狗杀掉死循环后同 manager 再 spawn 仍成功。
    let mgr = WorkerManager::new(make_bridge(), work_limits(200, 60_000, 1 << 20, 1));
    // 紧同步死循环：execute_script 不归还执行器，只有看门狗跨线程 terminate 能杀
    //（运行时无 setTimeout，计划里的 sleep 循环变体改用紧循环——两者都死在 budget）。
    let entry = write_entry("onmessage = () => { while (true) {} };");
    let id = spawn_worker(&mgr, &entry);
    let ticket = mgr
        .post(id, json_payload(serde_json::json!({ "x": 1 })), None)
        .expect("post");
    let err = within_5s(ticket.result())
        .await
        .expect_err("budget kill 应回错误信封");
    assert_eq!(
        err.kind,
        ErrorKind::Budget,
        "信封 kind 应为 budget: {err:?}"
    );
    poll_until(|| mgr.live() == 0, "worker slot freed after budget kill");
    let entry2 = write_entry(ECHO_ENTRY);
    // 同持 TRANSPILE_TEST_LOCK（约定见 spawn_worker）——断言只看 spawn 成败。
    assert!(
        {
            let _g = crate::bridge::transpile::TRANSPILE_TEST_LOCK
                .lock()
                .unwrap();
            mgr.spawn(&entry2, None).is_ok()
        },
        "名额已释放，spawn 应成功"
    );
    mgr.shutdown_join();
}

#[tokio::test(flavor = "current_thread")]
async fn entry_import_error_is_dead_at_spawn() {
    let mgr = WorkerManager::new(make_bridge(), work_limits(2000, 60_000, 1 << 20, 2));
    let entry = write_entry("import \"./definitely_missing_oj_worker_dep.ts\";\n");
    // 装载失败路径同样持锁（cached_transpile 在装载期运行，约定见 spawn_worker）。
    let err = {
        let _g = crate::bridge::transpile::TRANSPILE_TEST_LOCK
            .lock()
            .unwrap();
        mgr.spawn(&entry, None)
            .expect_err("装载错应同步 EntryCrashed")
    };
    assert!(matches!(err, SpawnError::EntryCrashed(_)), "{err}");
    assert_eq!(mgr.live(), 0, "装载失败的 worker 不得占名额");
    mgr.shutdown_join();
}

#[tokio::test(flavor = "current_thread")]
async fn terminate_rejects_inflight_with_kind_terminated() {
    let mgr = WorkerManager::new(make_bridge(), work_limits(2000, 60_000, 1 << 20, 2));
    let entry = write_entry(
        "onmessage = async (e) => { const t0 = Date.now(); while (Date.now() - t0 < 150) { await 0; } postMessage({echo: e.message.x}); };",
    );
    let id = spawn_worker(&mgr, &entry);
    let ticket = mgr
        .post(id, json_payload(serde_json::json!({ "x": 1 })), None)
        .expect("post");
    mgr.terminate(id);
    let err = within_5s(ticket.result())
        .await
        .expect_err("terminate 应回错误信封给在途工单");
    assert_eq!(err.kind, ErrorKind::Terminated, "{err:?}");
    // 死亡后 post → Dead(死亡信封)。
    match mgr.post(id, json_payload(serde_json::json!({ "x": 2 })), None) {
        Err(PostError::Dead(env)) => assert_eq!(env.kind, ErrorKind::Terminated, "{env:?}"),
        other => panic!("expected Dead, got {other:?}"),
    }
    mgr.shutdown_join();
}

#[tokio::test(flavor = "current_thread")]
async fn overweight_rejected_at_post() {
    let mgr = WorkerManager::new(make_bridge(), work_limits(2000, 60_000, 64, 2));
    let entry = write_entry(ECHO_ENTRY);
    let id = spawn_worker(&mgr, &entry);
    let big = WorkPayload {
        json: serde_json::Value::Null,
        bytes: Some(vec![0u8; 100]),
    };
    match mgr.post(id, big, None) {
        Err(PostError::Overweight(env)) => {
            assert_eq!(env.kind, ErrorKind::Overweight);
            assert!(
                env.message.contains("got=") && env.message.contains("limit="),
                "{env:?}"
            );
        }
        other => panic!("expected Overweight, got {other:?}"),
    }
    // 工人未受影响：正常消息仍能往返。
    let ticket = mgr
        .post(id, json_payload(serde_json::json!({ "x": 7 })), None)
        .expect("post after overweight reject");
    let reply = within_5s(ticket.result()).await.expect("reply");
    assert_eq!(reply.json, serde_json::json!({ "echo": 7 }));
    mgr.shutdown_join();
}

#[tokio::test(flavor = "current_thread")]
async fn sweep_idle_terminates_idle_worker() {
    let mgr = WorkerManager::new(make_bridge(), work_limits(2000, 100, 1 << 20, 2));
    let entry = write_entry(ECHO_ENTRY);
    let id = spawn_worker(&mgr, &entry);
    poll_until(|| mgr.live() == 0, "idle worker retired (live==0)");
    // 自尽留下的死亡信封：post 应 Dead(terminated)。
    match mgr.post(id, json_payload(serde_json::json!({ "x": 1 })), None) {
        Err(PostError::Dead(env)) => assert_eq!(env.kind, ErrorKind::Terminated, "{env:?}"),
        other => panic!("expected Dead after idle self-exit, got {other:?}"),
    }
    mgr.shutdown_join();
}

#[tokio::test(flavor = "current_thread")]
async fn sweep_generation_keeps_current_kills_old() {
    let mgr = WorkerManager::new(make_bridge(), work_limits(2000, 60_000, 1 << 20, 4));
    let e1 = write_entry(ECHO_ENTRY);
    let old = spawn_worker(&mgr, &e1);
    mgr.bump_generation();
    assert_eq!(mgr.generation(), 2);
    let e2 = write_entry(ECHO_ENTRY);
    let cur = spawn_worker(&mgr, &e2);
    mgr.sweep_generation(2);
    // 旧 id：已被换代清扫 → post 拒 Dead(terminated)。
    match mgr.post(old, json_payload(serde_json::json!({ "x": 1 })), None) {
        Err(PostError::Dead(env)) => assert_eq!(env.kind, ErrorKind::Terminated, "{env:?}"),
        other => panic!("expected Dead for swept worker, got {other:?}"),
    }
    // 新 id 存活且可正常往返。
    let ticket = mgr
        .post(cur, json_payload(serde_json::json!({ "x": 9 })), None)
        .expect("post to current-generation worker");
    let reply = within_5s(ticket.result()).await.expect("reply");
    assert_eq!(reply.json, serde_json::json!({ "echo": 9 }));
    mgr.shutdown_join();
}

/// 评审修复钉子：handler 正常返回但不 postMessage → 消息边界以 kind=handler 拒绝，
/// 不悬挂 PostTicket；名额不丢、busy 已释放、worker 可继续收下一条。
#[tokio::test(flavor = "current_thread")]
async fn no_reply_at_boundary_yields_handler_error() {
    let mgr = WorkerManager::new(make_bridge(), work_limits(2000, 60_000, 1 << 20, 2));
    // 设 onmessage 但不回包（消费 e 证明 dispatch 真实发生）。
    let entry = write_entry("onmessage = (e) => { e.message.x; };");
    let id = spawn_worker(&mgr, &entry);
    let ticket = mgr
        .post(id, json_payload(serde_json::json!({ "x": 1 })), None)
        .expect("post");
    let err = within_5s(ticket.result())
        .await
        .expect_err("无回包应落 handler 错误信封");
    assert_eq!(err.kind, ErrorKind::Handler, "{err:?}");
    assert_eq!(err.message, "worker handler returned without postMessage");
    assert_eq!(mgr.live(), 1, "名额不丢");
    // busy 已释放：下一条可收（不再 Busy），同样在边界落 handler 错误而非悬挂。
    // busy 清位在 dispatch 循环尾、回包路由在 dispatch 内——两刻度间裸 post 会撞
    // Busy（并行负载下实测会 flake），照 reply_wins_over_handler_error 先例做有界
    // Busy 重试；钉「可续收 + 边界兜底」语义，不钉时点。
    let deadline = Instant::now() + Duration::from_secs(5);
    let t2 = loop {
        match mgr.post(id, json_payload(serde_json::json!({ "x": 2 })), None) {
            Ok(t) => break t,
            Err(PostError::Busy) => {}
            Err(e) => panic!("busy 已释放，second post 被拒: {e:?}"),
        }
        assert!(
            Instant::now() < deadline,
            "second post never accepted within 5s"
        );
        std::thread::sleep(Duration::from_millis(1));
    };
    let err2 = within_5s(t2.result()).await.expect_err("第二条同样无回包");
    assert_eq!(err2.kind, ErrorKind::Handler, "{err2:?}");
    mgr.shutdown_join();
}

/// 评审修复钉子：单条消息多回包超 recv cap → 超出部分丢弃（无 panic、非悬挂），
/// cap 内回包按序可 take。
#[tokio::test(flavor = "current_thread")]
async fn recv_cap_overflow_drops_excess() {
    // max_slab_bytes=16：{i:N} 各 7 字节——首条进工单，#1/#2 进 recv（14B），
    // #3 记 21B 超 cap 丢弃。
    let mgr = WorkerManager::new(
        make_bridge(),
        WorkLimits {
            max_workers: 2,
            budget: Duration::from_millis(2000),
            max_message_bytes: 1 << 20,
            max_slab_bytes: 16,
            idle_ttl: Duration::from_secs(60),
            default_heap: None,
        },
    );
    let entry = write_entry(
        "onmessage = () => { postMessage({i:0}); postMessage({i:1}); postMessage({i:2}); postMessage({i:3}); };",
    );
    let id = spawn_worker(&mgr, &entry);
    let ticket = mgr
        .post(id, json_payload(serde_json::json!({ "x": 0 })), None)
        .expect("post");
    let reply = within_5s(ticket.result()).await.expect("首条回包进工单");
    // 等 dispatch 回到消息边界（4 笔 postMessage 全部尝试完毕）再排空：否则
    // 并行负载下测试的 take 会插进 worker 的 push 序列，#3 在排空后入队即可容纳
    //（cap 语义是时点占用，不是全局计数），断言失真——本用例钉「一次性超发丢弃」，
    // 必须在全部 push 落定后裁决。
    poll_until(|| !mgr.busy(id), "dispatch boundary");
    assert_eq!(reply.json, serde_json::json!({ "i": 0 }));
    let t1 = mgr.recv(id).expect("recv ticket #1");
    assert_eq!(
        within_5s(t1.next()).await.expect("recv #1").json,
        serde_json::json!({ "i": 1 })
    );
    let t2 = mgr.recv(id).expect("recv ticket #2");
    assert_eq!(
        within_5s(t2.next()).await.expect("recv #2").json,
        serde_json::json!({ "i": 2 })
    );
    // 超 cap 的 #3：200ms 有界等待内不再出现（丢弃，不 panic 不悬挂）。
    let t3 = mgr.recv(id).expect("recv ticket #3");
    let drained = tokio::time::timeout(Duration::from_millis(200), t3.next()).await;
    assert!(drained.is_err(), "超 cap 回包应被丢弃，实际 {drained:?}");
    mgr.shutdown_join();
}

/// 评审 R1 钉子：post 后不调 result() 直接弃置 ticket → Drop 守卫 mark_cancel
/// 同步归还记账。无守卫时「completed-never-taken」槽位滞留字节，post2 必 Overweight——
/// 测试据此判别（cap=16，两条 7B 工单必超）。
#[tokio::test(flavor = "current_thread")]
async fn dropped_ticket_releases_inflight_budget() {
    let mgr = WorkerManager::new(
        make_bridge(),
        WorkLimits {
            max_workers: 2,
            budget: Duration::from_millis(2000),
            max_message_bytes: 1 << 20,
            max_slab_bytes: 16,
            idle_ttl: Duration::from_secs(60),
            default_heap: None,
        },
    );
    let entry = write_entry(ECHO_ENTRY);
    let id = spawn_worker(&mgr, &entry);
    let t1 = mgr
        .post(id, json_payload(serde_json::json!({ "x": 1 })), None)
        .expect("post #1");
    drop(t1); // 弃置：不调 result() —— mark_cancel 同步归还记账
    // post2 可能撞上首条在途的 busy：有界重试；Overweight = 守卫未归还记账，判负。
    let deadline = Instant::now() + Duration::from_secs(5);
    let t2 = loop {
        match mgr.post(id, json_payload(serde_json::json!({ "x": 2 })), None) {
            Ok(t) => break t,
            Err(PostError::Busy) => {}
            Err(e) => panic!("弃置守卫应归还记账，post2 被拒: {e:?}"),
        }
        assert!(Instant::now() < deadline, "post2 never accepted within 5s");
        std::thread::sleep(Duration::from_millis(1));
    };
    let reply = within_5s(t2.result()).await.expect("post2 reply");
    assert_eq!(reply.json, serde_json::json!({ "echo": 2 }));
    mgr.shutdown_join();
}

/// 评审 R1 钉子：回包与 handler 异常共存 → first-result-wins，真实回包保留、
/// 错误丢弃；错误不杀 isolate，worker 可续收。
#[tokio::test(flavor = "current_thread")]
async fn reply_wins_over_handler_error() {
    let mgr = WorkerManager::new(make_bridge(), work_limits(2000, 60_000, 1 << 20, 2));
    let entry = write_entry(
        "onmessage = (e) => { postMessage({echo: e.message.x}); throw new Error(\"boom\"); };",
    );
    let id = spawn_worker(&mgr, &entry);
    let ticket = mgr
        .post(id, json_payload(serde_json::json!({ "x": 3 })), None)
        .expect("post");
    let reply = within_5s(ticket.result()).await.expect("真实回包应保留");
    assert_eq!(reply.json, serde_json::json!({ "echo": 3 }));
    // op 通道（Task 3 换装）下回包经 op_work_reply 在 busy 释放前即对调用方可见
    // （旧 stringify 通道在宿主收割后才 complete，busy 已释放）——第二笔 post 按
    // dropped_ticket 同款有界 Busy 重试；行为钉的是「worker 可续收」，不钉时点。
    let deadline = Instant::now() + Duration::from_secs(5);
    let t2 = loop {
        match mgr.post(id, json_payload(serde_json::json!({ "x": 4 })), None) {
            Ok(t) => break t,
            Err(PostError::Busy) => {}
            Err(e) => panic!("worker 应可续收，post2 被拒: {e:?}"),
        }
        assert!(Instant::now() < deadline, "post2 never accepted within 5s");
        std::thread::sleep(Duration::from_millis(1));
    };
    let reply2 = within_5s(t2.result()).await.expect("post2 reply");
    assert_eq!(reply2.json, serde_json::json!({ "echo": 4 }));
    mgr.shutdown_join();
}

// ===== Task 3：JS Worker 面（op 通道 + bootstrap Worker 类 + spec 解析）=====

use crate::bridge::module_loader::LoaderShared;
use crate::bridge::{Extras, ModuleCtx, SchemaRegistry, TaskExit};

/// 临时模块目录：manifest.yaml + api.js（免转译）+ worker entry "w.js"。
/// manifest 只是规范占位（spec 解析锚定装配 modules 表，不读 manifest）。
fn work_module_fx(api_js: &str, worker_js: Option<&str>) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "oj-work-js-{}-{}",
        std::process::id(),
        N.fetch_add(1, AtomicOrdering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).expect("mkdir work module dir");
    std::fs::write(
        dir.join("manifest.yaml"),
        "name: wm\ndesc: d\nversion: 0.1.0\n",
    )
    .unwrap();
    std::fs::write(dir.join("api.js"), api_js).unwrap();
    if let Some(w) = worker_js {
        std::fs::write(dir.join("w.js"), w).unwrap();
    }
    dir
}

/// 带 Extras.work + modules 表（键 = 模块目录）的 Bridge：op_work_new 的
/// base_dir 反查与 resolve_worker_entry 的 project_root 钳制都靠它。
fn work_bridge(dir: &Path, mgr: Option<Arc<WorkerManager>>) -> Bridge {
    Bridge::with_dbs_and_loader(
        HashMap::new(),
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
        Some(Arc::new(LoaderShared {
            project_root: dir.to_path_buf(),
            ts: false,
        })),
        Extras {
            work: mgr,
            modules: Arc::new(HashMap::from([(
                dir.to_string_lossy().into_owned(),
                ModuleCtx {
                    name: "wm".to_string(),
                    version: "0.1.0".into(),
                    deps: Arc::new(std::collections::HashSet::new()),
                    db: None,
                },
            )])),
            ..Default::default()
        },
    )
}

/// run_module 包装：持 TRANSPILE_TEST_LOCK（api/entry 装载碰进程全局转译缓存，
/// 约定见 spawn_worker；模块装载横跨整次 run_module——worker 线程在装载期调
/// cached_transpile，无法只圈同步段），信封 code=0 断言后回 data。
/// current_thread 测试 runtime：跨 await 持 std 锁无重入风险（同 ffi.rs 先例）。
#[allow(clippy::await_holding_lock)]
async fn work_run(b: &Bridge, api: &Path, handler: &str) -> serde_json::Value {
    let _g = crate::bridge::transpile::TRANSPILE_TEST_LOCK
        .lock()
        .unwrap();
    let cap = within_5s(b.run_module(api, handler, Default::default(), Duration::from_secs(30)))
        .await
        .unwrap_or_else(|e| panic!("run_module {handler} failed: {e}"));
    let v: serde_json::Value =
        serde_json::from_slice(&cap.body).unwrap_or_else(|e| panic!("envelope: {e}"));
    assert_eq!(v["code"], 0, "{handler}: {}", v["msg"]);
    v["data"].clone()
}

#[tokio::test(flavor = "current_thread")]
async fn js_worker_roundtrip() {
    let dir = work_module_fx(
        r#"export default { get: async () => {
            const w = new Worker("./w");
            const r = await w.post({ x: 2 });
            json.ok({ echo: r.echo });
        } };"#,
        Some("onmessage = (e) => { postMessage({ echo: e.message.x }); };\n"),
    );
    let mgr = WorkerManager::new(make_bridge(), work_limits(2000, 60_000, 1 << 20, 2));
    let b = work_bridge(&dir, Some(mgr.clone()));
    let data = work_run(&b, &dir.join("api.js"), "get").await;
    assert_eq!(
        data,
        serde_json::json!({ "echo": 2 }),
        "post 回包应直达消息体"
    );
    mgr.shutdown_join();
}

#[tokio::test(flavor = "current_thread")]
async fn js_worker_rejects_with_kind() {
    // 死循环 entry → 看门狗按预算杀 → post 以 kind=budget 信封 reject（胶水上抛）。
    let dir = work_module_fx(
        r#"export default { get: async () => {
            const w = new Worker("./w");
            try { await w.post({ x: 1 }); json.ok("no-reject"); }
            catch (e) { json.ok({ kind: e.kind }); }
        } };"#,
        Some("onmessage = () => { while (true) {} };\n"),
    );
    let mgr = WorkerManager::new(make_bridge(), work_limits(200, 60_000, 1 << 20, 2));
    let b = work_bridge(&dir, Some(mgr.clone()));
    let data = work_run(&b, &dir.join("api.js"), "get").await;
    assert_eq!(
        data["kind"], "budget",
        "reject 值应为信封且 kind 冻结: {data}"
    );
    mgr.shutdown_join();
}

#[tokio::test(flavor = "current_thread")]
async fn worker_unconfigured_throws() {
    let b = Bridge::new(
        Arc::new(InMemoryAccessor::new()),
        Arc::new(InMemoryKV::new()),
    );
    let err = within_5s(b.run(r#"new Worker("./w");"#))
        .await
        .expect_err("worker plane 未配置应同步抛");
    assert!(
        err.to_string().contains("worker plane not configured"),
        "{err}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn bytes_roundtrip() {
    // bytes 经第二参数 opts.bytes 传 Uint8Array；worker 以 postMessage(m, e.bytes)
    // 原样回传 → 主侧 reply.bytes 应为 Uint8Array 且逐字节相等。
    let dir = work_module_fx(
        r#"export default { get: async () => {
            const w = new Worker("./w");
            const r = await w.post({ n: 1 }, { bytes: new Uint8Array([1, 2, 3, 255, 0, 127]) });
            const b = r.bytes;
            const ok = b instanceof Uint8Array && b.length === 6 &&
              b[0] === 1 && b[1] === 2 && b[2] === 3 && b[3] === 255 && b[4] === 0 && b[5] === 127;
            json.ok({ ok, echo: r.message.n });
        } };"#,
        Some("onmessage = (e) => { postMessage(e.message, e.bytes); };\n"),
    );
    let mgr = WorkerManager::new(make_bridge(), work_limits(2000, 60_000, 1 << 20, 2));
    let b = work_bridge(&dir, Some(mgr.clone()));
    let data = work_run(&b, &dir.join("api.js"), "get").await;
    assert_eq!(
        data,
        serde_json::json!({ "ok": true, "echo": 1 }),
        "bytes 应逐字节无损往返且 message 不丢: {data}"
    );
    mgr.shutdown_join();
}

#[tokio::test(flavor = "current_thread")]
async fn worker_heap_limit_floor_rejects() {
    // 1MiB < 32MiB 下限 → op_work_new 同步抛（文案冻结，进 api-manual）。
    // 需已配置的 worker plane：manager 门禁在参数校验之前（主契约优先）。
    let dir = work_module_fx("export default { get: async () => json.ok(1) };", None);
    let mgr = WorkerManager::new(make_bridge(), work_limits(2000, 60_000, 1 << 20, 2));
    let b = work_bridge(&dir, Some(mgr.clone()));
    let cap = within_5s(b.run(
        r#"try { new Worker("./w", { heapLimitBytes: 1048576 }); json.ok("no-throw"); }
           catch (e) { json.ok({ msg: String(e && e.message || e) }); }"#,
    ))
    .await
    .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&cap.body).unwrap();
    assert_eq!(v["code"], 0, "{}", v["msg"]);
    assert!(
        v["data"]["msg"]
            .as_str()
            .unwrap()
            .contains("below minimum (32MiB)"),
        "{}",
        v["data"]["msg"]
    );
    mgr.shutdown_join();
}

/// 评审 R2 钉子（Important）：boundary 回收本笔 seq 的 replied 位 + 复位 cur_seq
/// ——否则持续繁忙 worker 的 replied 集随消息数无界增长。prune 后无回包补完成
/// （kind=handler）与 first-result-wins（真实回包保留）不受影响。
#[test]
fn boundary_prunes_replied_slot() {
    let mut w = WorkerRt {
        slab: Arc::new(WorkSlab::with_cap(4096)),
        recv: Arc::new(RecvBuffer::with_cap(4096)),
        inbox: HashMap::new(),
        replied: std::collections::HashSet::new(),
        cur_seq: None,
        max_message_bytes: u64::MAX,
        base_dir: PathBuf::new(),
    };
    // 64 笔消息周期：dispatch 置 cur_seq → 首条回包路由（等价插入代表
    // op_work_reply 的 replied.insert + slab.complete）→ boundary 收口。
    for seq in 0..64u64 {
        w.cur_seq = Some(seq);
        w.replied.insert(seq);
        boundary_settle(&mut w, None);
        assert!(w.replied.is_empty(), "第 {seq} 笔后 replied 应已回收");
        assert_eq!(w.cur_seq, None, "第 {seq} 笔后 cur_seq 应复位");
    }
    // 无回包路径不受 prune 影响：pending seq 的 boundary 以 kind=handler 补完成。
    let seq = w.slab.post(&bin_payload(10)).unwrap();
    w.cur_seq = Some(seq);
    boundary_settle(&mut w, None);
    let err = w
        .slab
        .take(seq)
        .expect("boundary 应回补完成")
        .expect_err("无回包应 handler 信封");
    assert_eq!(err.kind, ErrorKind::Handler);
    assert_eq!(err.message, "worker handler returned without postMessage");
    // 已回包再 boundary：first-result-wins（真实回包保留，handler 错误不覆写）。
    let seq2 = w.slab.post(&bin_payload(10)).unwrap();
    w.cur_seq = Some(seq2);
    w.replied.insert(seq2);
    w.slab
        .complete(seq2, Ok(json_payload(serde_json::json!({ "ok": 1 }))));
    boundary_settle(&mut w, None);
    assert!(w.replied.is_empty(), "已回包 seq 同样应被 prune");
    let reply = w
        .slab
        .take(seq2)
        .expect("工单结果在")
        .expect("真实回包应保留");
    assert_eq!(reply.json, serde_json::json!({ "ok": 1 }));
}

// ===== 终审修复波（v0.1.149 P0 review-fix）=====

/// 终审#1：per-post budgetMs 覆盖 manager 缺省预算——post(Some(150ms)) 打死循环
/// worker，kind=budget 且在缺省 60s 预算之前落定（deadline 断言，不钉精确值）。
#[tokio::test(flavor = "current_thread")]
async fn per_post_budget_overrides_manager_default() {
    let mgr = WorkerManager::new(make_bridge(), work_limits(60_000, 60_000, 1 << 20, 1));
    let entry = write_entry("onmessage = () => { while (true) {} };");
    let id = spawn_worker(&mgr, &entry);
    let t0 = Instant::now();
    let ticket = mgr
        .post(
            id,
            json_payload(serde_json::json!({ "x": 1 })),
            Some(Duration::from_millis(150)),
        )
        .expect("post");
    let err = within_5s(ticket.result())
        .await
        .expect_err("per-post budget 应杀死循环");
    assert_eq!(err.kind, ErrorKind::Budget, "{err:?}");
    assert!(
        t0.elapsed() < Duration::from_secs(4),
        "应按 150ms 量级落定而非缺省 60s 预算，实测 {:?}",
        t0.elapsed()
    );
    poll_until(|| mgr.live() == 0, "slot freed after per-post budget kill");
    mgr.shutdown_join();
}

/// 终审#4：忙者（在跑死循环）terminate 即时收敛——不等待预算边界（缺省 60s），
/// 在途 ticket 落 kind=terminated，名额即时归还。
#[tokio::test(flavor = "current_thread")]
async fn terminate_busy_worker_kills_inflight_immediately() {
    let mgr = WorkerManager::new(make_bridge(), work_limits(60_000, 60_000, 1 << 20, 1));
    let entry = write_entry("onmessage = () => { while (true) {} };");
    let id = spawn_worker(&mgr, &entry);
    let t0 = Instant::now();
    let ticket = mgr
        .post(id, json_payload(serde_json::json!({ "x": 1 })), None)
        .expect("post");
    poll_until(|| mgr.busy(id), "dispatch in flight");
    mgr.terminate(id);
    let err = within_5s(ticket.result())
        .await
        .expect_err("忙者 terminate 应回死亡信封给在途工单");
    assert_eq!(err.kind, ErrorKind::Terminated, "{err:?}");
    assert!(
        t0.elapsed() < Duration::from_secs(4),
        "terminate 应即时收敛（不等 60s 预算边界），实测 {:?}",
        t0.elapsed()
    );
    assert_eq!(mgr.live(), 0, "名额已归还");
    mgr.shutdown_join();
}

/// 终审#2 回包方向 overweight 闸（首条）：回包超 max_message_bytes → 工单以
/// kind=overweight 完成（post 落 Err），worker 存活可续收。
#[tokio::test(flavor = "current_thread")]
async fn reply_overweight_first_rejected_at_post() {
    let mgr = WorkerManager::new(make_bridge(), work_limits(2000, 60_000, 64, 2));
    // 回包 {"h":"<70 chars>"} = 77 字节 > 64。
    let entry = write_entry(
        "onmessage = () => { postMessage({h:\"0123456789012345678901234567890123456789012345678901234567890123456789\"}); };",
    );
    let id = spawn_worker(&mgr, &entry);
    let ticket = mgr
        .post(id, json_payload(serde_json::json!({ "x": 0 })), None)
        .expect("入站载荷 6 字节应在闸内");
    let err = within_5s(ticket.result())
        .await
        .expect_err("回包超限应落 overweight");
    assert_eq!(err.kind, ErrorKind::Overweight, "{err:?}");
    assert!(err.message.contains("worker reply overweight"), "{err:?}");
    // worker 存活：第二条同样走完（不 crash 不悬挂）。回包路由先于 busy 释放
    //（op_work_reply 在 dispatch 内 complete，busy 在循环尾才清位）——并行负载下
    // 裸 post 会撞 Busy；照 reply_wins_over_handler_error 先例做有界 Busy 重试，
    // 钉「可续收」不钉时点。
    let deadline = Instant::now() + Duration::from_secs(5);
    let t2 = loop {
        match mgr.post(id, json_payload(serde_json::json!({ "x": 1 })), None) {
            Ok(t) => break t,
            Err(PostError::Busy) => {}
            Err(e) => panic!("worker 应可续收，second post 被拒: {e:?}"),
        }
        assert!(
            Instant::now() < deadline,
            "second post never accepted within 5s"
        );
        std::thread::sleep(Duration::from_millis(1));
    };
    let err2 = within_5s(t2.result()).await.expect_err("第二条同超限");
    assert_eq!(err2.kind, ErrorKind::Overweight);
    mgr.shutdown_join();
}

/// 终审#2（后续分支）+ Minor#4：首条回包进工单、第二条回包超限 → worker 侧
/// postMessage 抛带 kind 的错误（胶水保形状）→ worker 捕获后回 {caught: kind} 进
/// recv——caught 值即 #2 后续分支与 #8 错误保 kind 的联合证明。
#[tokio::test(flavor = "current_thread")]
async fn reply_overweight_subsequent_throws_with_kind() {
    let mgr = WorkerManager::new(make_bridge(), work_limits(2000, 60_000, 64, 2));
    let entry = write_entry(
        r#"onmessage = () => { postMessage({ok:1}); try { postMessage({h:"0123456789012345678901234567890123456789012345678901234567890123456789"}); } catch (err) { postMessage({caught: err.kind}); } };"#,
    );
    let id = spawn_worker(&mgr, &entry);
    let ticket = mgr
        .post(id, json_payload(serde_json::json!({ "x": 0 })), None)
        .expect("post");
    let reply = within_5s(ticket.result()).await.expect("首条回包应进工单");
    assert_eq!(reply.json, serde_json::json!({ "ok": 1 }));
    let t1 = mgr.recv(id).expect("recv ticket");
    let second = within_5s(t1.next()).await.expect("caught 回包应进 recv");
    assert_eq!(
        second.json,
        serde_json::json!({ "caught": "overweight" }),
        "postMessage 错误应保 kind（终审 Minor#4）: {:?}",
        second.json
    );
    mgr.shutdown_join();
}

/// 终审#1（JS 面）：w.post(msg, {budgetMs:150}) 经 op_work_post 覆盖构造期预算——
/// manager 缺省 5000ms，kill 须在 3000ms 内落定 kind=budget（不钉精确值）。
#[tokio::test(flavor = "current_thread")]
async fn js_worker_post_budget_ms_overrides() {
    let dir = work_module_fx(
        r#"export default { get: async () => {
            const w = new Worker("./w");
            const t0 = Date.now();
            try { await w.post({ x: 1 }, { budgetMs: 150 }); json.ok("no-reject"); }
            catch (e) { json.ok({ kind: e.kind, ms: Date.now() - t0 }); }
        } };"#,
        Some("onmessage = () => { while (true) {} };\n"),
    );
    let mgr = WorkerManager::new(make_bridge(), work_limits(5000, 60_000, 1 << 20, 2));
    let b = work_bridge(&dir, Some(mgr.clone()));
    let data = work_run(&b, &dir.join("api.js"), "get").await;
    assert_eq!(data["kind"], "budget", "per-post 预算应生效: {data}");
    assert!(
        data["ms"].as_u64().is_some_and(|ms| ms < 3000),
        "应在 150ms 量级落定而非缺省 5000ms，实测 {}ms",
        data["ms"]
    );
    mgr.shutdown_join();
}

/// 评审回归：构造期 / per-post `budgetMs: 0` 视为未声明，回落缺省预算而非武装
/// 0ms 看门狗立即强杀 worker。
#[tokio::test(flavor = "current_thread")]
async fn js_worker_zero_budget_falls_back_to_default() {
    let dir = work_module_fx(
        r#"export default { get: async () => {
            const w = new Worker("./w", { budgetMs: 0 });
            try {
              const r = await w.post({ x: 1 }, { budgetMs: 0 });
              w.terminate();
              json.ok({ ok: true, r });
            } catch (e) { json.ok({ ok: false, kind: e.kind }); }
        } };"#,
        Some(
            "onmessage = async (e) => { const t0 = Date.now(); while (Date.now() - t0 < 100) { await 0; } postMessage({echo: e.message.x}); };\n",
        ),
    );
    let mgr = WorkerManager::new(make_bridge(), work_limits(2000, 60_000, 1 << 20, 2));
    let b = work_bridge(&dir, Some(mgr.clone()));
    let data = work_run(&b, &dir.join("api.js"), "get").await;
    assert_eq!(
        data["ok"], true,
        "budgetMs: 0 应回落缺省预算而非秒杀: {data}"
    );
    mgr.shutdown_join();
}
/// terminated（忙者即时收敛路径）触发。
#[tokio::test(flavor = "current_thread")]
async fn js_worker_onerror_death_whitelist() {
    let dir = work_module_fx(
        r#"export default { get: async () => {
            const out = { onerrorBusy: false, busyKind: null, deadKind: null, onerrorDead: false };
            const w = new Worker("./w");
            const p1 = w.post({ x: 1 });
            w.onerror = () => { out.onerrorBusy = true; };
            try { await w.post({ x: 2 }); } catch (e) { out.busyKind = e.kind; }
            await p1;
            w.onerror = () => { out.onerrorDead = true; };
            const p3 = w.post({ x: 3 });
            w.terminate();
            try { await p3; } catch (e) { out.deadKind = e.kind; }
            json.ok(out);
        } };"#,
        Some(
            "onmessage = async (e) => { const t0 = Date.now(); while (Date.now() - t0 < 150) { await 0; } postMessage({echo: e.message.x}); };\n",
        ),
    );
    let mgr = WorkerManager::new(make_bridge(), work_limits(2000, 60_000, 1 << 20, 2));
    let b = work_bridge(&dir, Some(mgr.clone()));
    let data = work_run(&b, &dir.join("api.js"), "get").await;
    assert_eq!(data["busyKind"], "busy", "在途再 post 应 busy: {data}");
    assert_eq!(
        data["onerrorBusy"], false,
        "busy 门禁类不得触发 onerror（终审#5）: {data}"
    );
    assert_eq!(
        data["deadKind"], "terminated",
        "terminate 应回 kind=terminated（终审#4 忙者即时收敛）: {data}"
    );
    assert_eq!(
        data["onerrorDead"], true,
        "terminated 死亡类应触发 onerror: {data}"
    );
    mgr.shutdown_join();
}

// ===== T5（v0.1.150 P1a）：嵌套配额 / task 锚点 / worker shim 面 =====

const SHA1_ABC: &str = "a9993e364706816aba3e25717850c26c9cd0d89d";

/// T5 夹具临时目录（进程 id + 用例名 + 原子计数，先清残再建）。
fn t5_dir(name: &str) -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "oj-work-t5-{name}-{}-{}",
        std::process::id(),
        N.fetch_add(1, AtomicOrdering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir t5 dir");
    dir
}

/// 带 loader + 槽位 work 的 Bridge（T5 夹具）：project_root = dir（worker spec 的
/// ensure_within 钳制与 node: shim 的 loader 映射都依赖它）；Extras.work 从槽读
/// Weak——manager 建成回填后 upgrade。这正是 serve 装配（app.rs work_slot）的
/// 同款解环：worker isolate 的 `new Worker` 经同一 StableState.work 烘焙链拿回
/// 同一 manager（嵌套配额天然共享的前提）。
fn loader_bridge(
    dir: &Path,
    slot: &Arc<std::sync::OnceLock<std::sync::Weak<WorkerManager>>>,
) -> Bridge {
    Bridge::with_dbs_and_loader(
        HashMap::new(),
        Arc::new(InMemoryKV::new()),
        SchemaRegistry::new(),
        false,
        Some(Arc::new(LoaderShared {
            project_root: dir.to_path_buf(),
            ts: false,
        })),
        Extras {
            work: slot.get().and_then(std::sync::Weak::upgrade),
            ..Default::default()
        },
    )
}

fn loader_make(
    dir: PathBuf,
    slot: Arc<std::sync::OnceLock<std::sync::Weak<WorkerManager>>>,
) -> BridgeMake {
    Arc::new(move || loader_bridge(&dir, &slot))
}

/// 嵌套 worker 计入同 manager 配额（裁决 2）：worker entry 内 `new Worker` 成功且
/// manager.live() 计入（外层 + 嵌套 = 2，同一 manager）；max_workers=1 时嵌套
/// spawn 同步抛 worker limit reached（文案冻结），名额不被嵌套侵占。
#[tokio::test(flavor = "current_thread")]
async fn nested_worker_shares_quota() {
    // 腿 1：嵌套成功 + live()==2。
    let dir = t5_dir("nested-ok");
    let outer = dir.join("w.js");
    std::fs::write(
        &outer,
        "onmessage = async (e) => { const n = new Worker('./nested'); const r = await n.post({x: e.message.x}); postMessage({echo: r.echo}); };",
    )
    .unwrap();
    std::fs::write(dir.join("nested.js"), ECHO_ENTRY).unwrap();
    let slot = Arc::new(std::sync::OnceLock::new());
    let mgr = WorkerManager::new(
        loader_make(dir.clone(), slot.clone()),
        work_limits(5000, 60_000, 1 << 20, 4),
    );
    slot.set(Arc::downgrade(&mgr)).expect("slot set once");
    let id = spawn_worker(&mgr, &outer);
    let ticket = mgr
        .post(id, json_payload(serde_json::json!({ "x": 3 })), None)
        .expect("post");
    let reply = within_5s(ticket.result()).await.expect("reply");
    assert_eq!(
        reply.json,
        serde_json::json!({ "echo": 3 }),
        "{:?}",
        reply.json
    );
    poll_until(
        || mgr.live() == 2,
        "nested worker counted in manager live()",
    );
    mgr.shutdown_join();

    // 腿 2：max_workers=1 → 嵌套 spawn 超限，错误信封带 worker limit reached。
    let dir2 = t5_dir("nested-limit");
    let outer2 = dir2.join("w.js");
    std::fs::write(
        &outer2,
        "onmessage = async () => { try { const n = new Worker('./nested'); await n.post({x:1}); postMessage({ok:true}); } catch (e) { postMessage({ok:false, msg: String(e && e.message || e)}); } };",
    )
    .unwrap();
    std::fs::write(dir2.join("nested.js"), ECHO_ENTRY).unwrap();
    let slot2 = Arc::new(std::sync::OnceLock::new());
    let mgr2 = WorkerManager::new(
        loader_make(dir2.clone(), slot2.clone()),
        work_limits(5000, 60_000, 1 << 20, 1),
    );
    slot2.set(Arc::downgrade(&mgr2)).expect("slot set once");
    let id2 = spawn_worker(&mgr2, &outer2);
    let ticket2 = mgr2
        .post(id2, json_payload(serde_json::json!({ "x": 0 })), None)
        .expect("post");
    let reply2 = within_5s(ticket2.result()).await.expect("reply2");
    assert_eq!(
        reply2.json["ok"], false,
        "嵌套超限应 reject: {:?}",
        reply2.json
    );
    assert!(
        reply2.json["msg"]
            .as_str()
            .unwrap_or("")
            .contains("worker limit reached"),
        "超限文案应冻结: {:?}",
        reply2.json
    );
    assert_eq!(mgr2.live(), 1, "嵌套被拒后仅外层占名额");
    mgr2.shutdown_join();
}

/// task 上下文的 `new Worker` 锚点（brief `task_worker_base_dir_resolves`）：任务
/// 经 run_task 驱动，无模块上下文 → base_dir 回落 = 任务文件自身目录（run_task
/// 注入 ReqState.base_dir），spec './w' 解析落在 tasks/ 下。
#[tokio::test(flavor = "current_thread")]
async fn task_worker_base_dir_resolves() {
    // entry 全 .js（直读不转译，无 transpile 计数器面）——无需 TRANSPILE_TEST_LOCK。
    let dir = t5_dir("task-anchor");
    std::fs::create_dir_all(dir.join("tasks")).unwrap();
    std::fs::write(dir.join("tasks").join("w.js"), ECHO_ENTRY).unwrap();
    std::fs::write(
        dir.join("tasks").join("task_worker.js"),
        "const w = new Worker('./w');\nconst r = await w.post({x: 5});\nif (r.echo !== 5) throw new Error('BAD=' + JSON.stringify(r));\n",
    )
    .unwrap();
    let slot = Arc::new(std::sync::OnceLock::new());
    let mgr = WorkerManager::new(
        loader_make(dir.clone(), slot.clone()),
        work_limits(5000, 60_000, 1 << 20, 2),
    );
    slot.set(Arc::downgrade(&mgr)).expect("slot set once");
    let b = loader_bridge(&dir, &slot);
    let exit = within_5s(b.run_task(
        &dir.join("tasks").join("task_worker.js"),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
        Duration::from_secs(30),
    ))
    .await;
    assert!(
        matches!(exit, TaskExit::Stopped),
        "task 内嵌套 spawn+roundtrip 应 TLA 完成: {exit:?}"
    );
    mgr.shutdown_join();
}

/// worker isolate 的 shim 面（裁决 4，T3 遗留腿）：worker entry 内 node:crypto
/// 经 loader 映射的 lazy ESM 可用（bootstrap 桥是全 runtime 的），向量独立预置。
#[tokio::test(flavor = "current_thread")]
async fn worker_shim_surface_available() {
    // entry 全 .js（直读不转译，无 transpile 计数器面）——无需 TRANSPILE_TEST_LOCK。
    let dir = t5_dir("shim");
    std::fs::write(
        dir.join("w.js"),
        "onmessage = async (e) => { const nc = await import('node:crypto'); postMessage({ hex: nc.createHash('sha1').update(String(e.message.s)).digest('hex') }); };",
    )
    .unwrap();
    let slot = Arc::new(std::sync::OnceLock::new());
    let mgr = WorkerManager::new(
        loader_make(dir.clone(), slot.clone()),
        work_limits(5000, 60_000, 1 << 20, 2),
    );
    slot.set(Arc::downgrade(&mgr)).expect("slot set once");
    let id = spawn_worker(&mgr, &dir.join("w.js"));
    let ticket = mgr
        .post(id, json_payload(serde_json::json!({ "s": "abc" })), None)
        .expect("post");
    let reply = within_5s(ticket.result()).await.expect("reply");
    assert_eq!(reply.json["hex"], SHA1_ABC, "{:?}", reply.json);
    mgr.shutdown_join();
}

/// 终审 Minor#5：terminate 后同句柄 post 报 kind=terminated（不再 crashed
/// "unknown worker handle"——句柄条目保留，死亡信封经 manager dead 门禁取真值）。
#[tokio::test(flavor = "current_thread")]
async fn js_post_after_terminate_reports_terminated() {
    let dir = work_module_fx(
        r#"export default { get: async () => {
            const w = new Worker("./w");
            w.terminate();
            try { await w.post({ x: 1 }); json.ok("no-reject"); }
            catch (e) { json.ok({ kind: e.kind }); }
        } };"#,
        Some(ECHO_ENTRY),
    );
    let mgr = WorkerManager::new(make_bridge(), work_limits(2000, 60_000, 1 << 20, 2));
    let b = work_bridge(&dir, Some(mgr.clone()));
    let data = work_run(&b, &dir.join("api.js"), "get").await;
    assert_eq!(
        data["kind"], "terminated",
        "terminate 后同句柄 post 应 terminated 而非 crashed: {data}"
    );
    mgr.shutdown_join();
}

/// 句柄表 reap（v0.1.154 审查 important#1）：`new Worker` 生成新句柄时按 manager
/// dead 门禁 reap 已死条目（terminate/看门狗/OOM/idle 清扫）。terminate → 再生
/// 一个 Worker 后旧句柄落 "unknown worker handle"（crashed）；Minor#5 只承诺
/// terminate 到 reap 之间的 terminated 语义（上测钉），reap 后句柄失效是 reap
/// 的既定代价——换来池化 runtime 不复读累积。
#[tokio::test(flavor = "current_thread")]
async fn js_handle_entry_reaped_on_respawn() {
    let dir = work_module_fx(
        r#"export default { get: async () => {
            const w1 = new Worker("./w");
            w1.terminate();
            const w2 = new Worker("./w");
            try { await w1.post({ x: 1 }); json.ok("no-reject"); }
            catch (e) { json.ok({ kind: e.kind, msg: e.message }); }
        } };"#,
        Some(ECHO_ENTRY),
    );
    let mgr = WorkerManager::new(make_bridge(), work_limits(2000, 60_000, 1 << 20, 2));
    let b = work_bridge(&dir, Some(mgr.clone()));
    let data = work_run(&b, &dir.join("api.js"), "get").await;
    assert_eq!(
        data["kind"], "crashed",
        "reap 后旧句柄 post 应落 crashed 信封: {data}"
    );
    assert!(
        data["msg"]
            .as_str()
            .is_some_and(|m| m.contains("unknown worker handle")),
        "reap 后旧句柄应报 unknown worker handle: {data}"
    );
    mgr.shutdown_join();
}

// ===== T6（v0.1.150 P1a）：heap 50% 前置闸（spec §5.1）=====

/// heap 64MiB + msg 缺省 128MiB → 闸 = min(128MiB, 64MiB/2) = 32MiB：40MiB 消息
/// 被拒 overweight，limit 数字 = 实际生效的 min 值（33554432）；worker 不受伤可续收。
#[tokio::test(flavor = "current_thread")]
async fn heap_half_gate_blocks_early() {
    let mgr = WorkerManager::new(
        make_bridge(),
        work_limits(2000, 60_000, 128 * 1024 * 1024, 2),
    );
    let entry = write_entry(ECHO_ENTRY);
    // 显式 heap 限额 spawn（spawn_worker 助手钉死 None，这里直调持锁）。
    let id = {
        let _g = crate::bridge::transpile::TRANSPILE_TEST_LOCK
            .lock()
            .unwrap();
        mgr.spawn(&entry, Some(64 * 1024 * 1024))
            .expect("spawn with explicit heap limit")
    };
    // 40MiB 载荷 + 4（json null 记账口径）> 32MiB 闸 → 拒（先于 slab/handler）。
    match mgr.post(id, bin_payload(40 * 1024 * 1024), None) {
        Err(PostError::Overweight(env)) => {
            assert_eq!(env.kind, ErrorKind::Overweight);
            assert!(
                env.message.contains("got=41943044"),
                "got 应为载荷实长: {env:?}"
            );
            assert!(
                env.message.contains("limit=33554432"),
                "limit 应为生效的 min(msg, heap/2) 值: {env:?}"
            );
        }
        other => panic!("expected Overweight at heap/2 gate, got {other:?}"),
    }
    // 闸只拦投递口：worker 未受伤，小消息照常往返。
    let ticket = mgr
        .post(id, json_payload(serde_json::json!({ "x": 1 })), None)
        .expect("post after gate reject");
    let reply = within_5s(ticket.result()).await.expect("reply");
    assert_eq!(reply.json, serde_json::json!({ "echo": 1 }));
    mgr.shutdown_join();
}

/// 缺省配置闸不变（钉子）：生产缺省 = heap 256MiB + msg 128MiB →
/// min(128MiB, 256MiB/2) = 128MiB，与旧判定（仅 msg）逐字节同值——存量零漂移。
/// WorkCfg 无 heap 键，等比缩小版（÷16）经装配链等价物构造：default_heap=16MiB
///（生产装配注入 server.js_heap_limit 的同一入口）+ msg=8MiB → 闸 = min(8MiB,
/// 16MiB/2) = 8MiB——7MiB 过 / 9MiB 拒（limit=8388608），与缺省 127MiB 过 /
/// 129MiB 拒同构。heap ≥ 2×msg 时 heap/2 不收缩闸值，此即「行为不变」判据本身，
/// 故本用例实现前后同绿（特征钉，非行为变更测试）。
#[tokio::test(flavor = "current_thread")]
async fn default_config_gate_unchanged() {
    let limits = WorkLimits {
        default_heap: Some(16 * 1024 * 1024),
        max_message_bytes: 8 * 1024 * 1024,
        ..work_limits(2000, 60_000, 8 * 1024 * 1024, 2)
    };
    let mgr = WorkerManager::new(make_bridge(), limits);
    // 小回包 entry（不回显 7MiB 载荷，recv/slab 闸不掺和本用例的判定）。
    let entry = write_entry(
        "globalThis.onmessage = (e) => { void e.message; postMessage({ ok: true }); };",
    );
    let id = spawn_worker(&mgr, &entry); // spawn(None) → default_heap 16MiB 生效
    // 7MiB < 8MiB 闸：过并往返。
    let ticket = mgr
        .post(id, bin_payload(7 * 1024 * 1024 - 4), None)
        .expect("7MiB below default gate should pass");
    let reply = within_5s(ticket.result()).await.expect("reply");
    assert_eq!(reply.json, serde_json::json!({ "ok": true }));
    // 9MiB > 8MiB 闸：拒，limit = 生效 min 值 8388608。回包路由先于 busy 释放
    //（op_work_reply 在 dispatch 内 complete，busy 在循环尾清位）——有界 Busy
    // 重试（reply_wins_over_handler_error 先例），钉「闸值」不钉时点。
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match mgr.post(id, bin_payload(9 * 1024 * 1024), None) {
            Err(PostError::Overweight(env)) => {
                assert!(env.message.contains("got=9437188"), "{env:?}");
                assert!(env.message.contains("limit=8388608"), "{env:?}");
                break;
            }
            Err(PostError::Busy) => {}
            other => panic!("expected Overweight at default gate, got {other:?}"),
        }
        assert!(
            Instant::now() < deadline,
            "9MiB post never judged within 5s"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    // worker 仍在，可续收（同样绕开 busy 释放窗口）。
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match mgr.post(id, json_payload(serde_json::json!({ "x": 2 })), None) {
            Ok(_) => break,
            Err(PostError::Busy) => {}
            other => panic!("worker should keep serving, got {other:?}"),
        }
        assert!(Instant::now() < deadline, "trailing post never accepted");
        std::thread::sleep(Duration::from_millis(1));
    }
    mgr.shutdown_join();
}
