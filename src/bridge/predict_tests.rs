//! predict 网关校验核测试（REQ-PREDICT v0.1.145）：dataScope fail-closed 与
//! consent 授权表纯函数矩阵。合规红线（计划 Review Focus 1/2）：
//! - 部分越界必须**整体拒绝**并点名越界项，绝不静默裁剪后继续执行；
//! - 拒绝路径结构化（拒绝原因可审计），无任何「放行但记警告」形态。

use std::ffi::c_void;

use oj_plugin_ffi::{FfiFuture, GenericVtable, RResult, RString, ready_err, ready_ok};

use super::handle_core::Owner;
use super::predict::{
    CancelOutcome, CancelledTicketRegistry, ConsentDeny, ConsentGrant, validate_consent,
    validate_scope,
};

fn owner(user: &str) -> Owner {
    Owner {
        tenant: None,
        user: Some(user.to_string()),
        module: None,
        source: "test",
    }
}

/// 测试用 track 简写：零凭据元数据取固定值（审计形状在 op 层另测）。
fn track(reg: &CancelledTicketRegistry, ticket: &str, owner: &Owner) {
    reg.track(
        ticket,
        owner,
        "fp0123456789",
        &["db:crm.orders".to_string()],
        "g-test",
    );
}

/// BDD: 取消票据登记 / 查询 / 幂等。
/// Given 注册表在装配期创建，run 登记 ticket
/// When cancel(t) 置位，再查 is_cancelled
/// Then 结果被标记取消；重复 cancel 幂等（第二次 AlreadyCancelled 仍 true）
#[test]
fn given_tracked_ticket_when_cancel_then_late_result_is_droppable_and_idempotent() {
    let reg = CancelledTicketRegistry::new();
    let u = owner("alice");
    track(&reg, "gt-1", &u);
    assert!(!reg.is_cancelled("gt-1"), "登记不等于取消");
    assert_eq!(reg.mark_cancelled("gt-1", &u), CancelOutcome::Cancelled);
    assert!(reg.is_cancelled("gt-1"), "取消后迟到结果须可判丢弃");
    assert_eq!(
        reg.mark_cancelled("gt-1", &u),
        CancelOutcome::AlreadyCancelled,
        "重复 cancel 幂等"
    );
    assert!(CancelOutcome::AlreadyCancelled.is_cancelled());
}

/// BDD: 跨 owner cancel 被拒（防任意调用方取消他人 ticket）。
/// Given ticket 归属 alice
/// When bob 尝试 cancel
/// Then Forbidden 且不置位（alice 的迟到结果判定不受影响）
#[test]
fn given_foreign_owner_when_cancel_then_forbidden_and_not_marked() {
    let reg = CancelledTicketRegistry::new();
    track(&reg, "gt-2", &owner("alice"));
    assert_eq!(
        reg.mark_cancelled("gt-2", &owner("bob")),
        CancelOutcome::Forbidden
    );
    assert!(!reg.is_cancelled("gt-2"), "越权取消不得置位");
    // 同 tenant 不同 user 也不算同主体
    let mut alice_tenant = owner("alice");
    alice_tenant.tenant = Some("t1".to_string());
    assert_eq!(
        reg.mark_cancelled("gt-2", &alice_tenant),
        CancelOutcome::Forbidden
    );
}

/// BDD: 票据快照带 run 侧零凭据元数据（cancel 审计复用；未知票 None）。
/// Given run 以 fp/sources/grantId 登记 ticket
/// When  cancel 前取快照
/// Then  元数据完整且 cancelled=false；未知票快照为 None
#[test]
fn given_tracked_ticket_when_snapshot_then_audit_metadata_preserved() {
    let reg = CancelledTicketRegistry::new();
    let u = owner("alice");
    reg.track(
        "gt-snap",
        &u,
        "deadbeef1234",
        &["db:crm.orders".to_string(), "db:crm.users".to_string()],
        "g-2026",
    );
    let snap = reg
        .snapshot("gt-snap")
        .expect("tracked ticket has snapshot");
    assert_eq!(snap.fp, "deadbeef1234");
    assert_eq!(snap.sources, vec!["db:crm.orders", "db:crm.users"]);
    assert_eq!(snap.grant_id, "g-2026");
    assert!(!snap.cancelled);
    assert!(reg.snapshot("gt-unknown").is_none());
}

/// BDD: 未知 ticket 取消返回 Unknown（不创建条目、不误置位）。
#[test]
fn given_unknown_ticket_when_cancel_then_unknown() {
    let reg = CancelledTicketRegistry::new();
    assert_eq!(
        reg.mark_cancelled("gt-never", &owner("alice")),
        CancelOutcome::Unknown
    );
    assert!(!reg.is_cancelled("gt-never"));
    assert_eq!(reg.len(), 0, "未知票不得写入注册表");
}

/// BDD: 注册表有界——超过上界 FIFO 淘汰最老票（cancel 洪泛不无界增长）。
#[test]
fn given_flood_of_tickets_when_track_then_bounded_fifo_eviction() {
    let reg = CancelledTicketRegistry::new();
    let u = owner("alice");
    for i in 0..(super::predict::MAX_TRACKED_TICKETS + 10) {
        track(&reg, &format!("gt-{i}"), &u);
    }
    assert_eq!(reg.len(), super::predict::MAX_TRACKED_TICKETS);
    // 最老的 10 张已被淘汰 → 取消返回 Unknown；最新的仍在。
    assert_eq!(reg.mark_cancelled("gt-0", &u), CancelOutcome::Unknown);
    assert_eq!(
        reg.mark_cancelled(
            &format!("gt-{}", super::predict::MAX_TRACKED_TICKETS + 5),
            &u
        ),
        CancelOutcome::Cancelled
    );
}

fn grant(id: &str, scopes: &[&str], not_after_ms: Option<u64>) -> ConsentGrant {
    ConsentGrant {
        id: id.to_string(),
        scopes: scopes.iter().map(|s| s.to_string()).collect(),
        not_after_ms,
    }
}

// ---------- validate_scope：dataScope 白名单 fail-closed ----------

#[test]
fn scope_exact_hit_passes() {
    let allowed = vec!["db:crm.orders".to_string()];
    assert_eq!(validate_scope(&["db:crm.orders"], &allowed), Ok(()));
}

#[test]
fn scope_wildcard_db_level_hits() {
    let allowed = vec!["db:crm.*".to_string()];
    assert_eq!(validate_scope(&["db:crm.orders"], &allowed), Ok(()));
    assert_eq!(validate_scope(&["db:crm.users"], &allowed), Ok(()));
}

#[test]
fn partial_overreach_denies_whole_with_named_violations() {
    // 合规红线：一条越界 → 整体拒绝（Err），点名全部越界项——绝不裁剪放行。
    let allowed = vec!["db:crm.*".to_string()];
    let err = validate_scope(&["db:crm.orders", "db:hr.salary"], &allowed).unwrap_err();
    assert_eq!(err, vec!["db:hr.salary".to_string()]);
}

#[test]
fn all_overreach_names_every_entry() {
    let allowed = vec!["db:crm.orders".to_string()];
    let err = validate_scope(&["db:x.a", "db:y.b"], &allowed).unwrap_err();
    assert_eq!(err, vec!["db:x.a".to_string(), "db:y.b".to_string()]);
}

#[test]
fn empty_sources_is_trivially_in_scope() {
    // 空声明 = 不触任何源；网关侧若要求非空由 op 层把 pql 判空（校验核只管白名单匹配）。
    let allowed = vec!["db:crm.*".to_string()];
    assert_eq!(validate_scope(&[], &allowed), Ok(()));
}

#[test]
fn empty_allowlist_denies_everything() {
    let err = validate_scope(&["db:crm.orders"], &[]).unwrap_err();
    assert_eq!(err, vec!["db:crm.orders".to_string()]);
}

#[test]
fn malformed_non_db_source_is_violation() {
    // 非 "db:" 前缀的源声明永不命中白名单（fail-closed）。
    let allowed = vec!["db:crm.*".to_string()];
    let err = validate_scope(&["kv:cache"], &allowed).unwrap_err();
    assert_eq!(err, vec!["kv:cache".to_string()]);
}

// ---------- validate_consent：授权表校验 ----------

#[test]
fn consent_hit_passes_and_returns_grant() {
    let grants = vec![grant("g1", &["forecast.monthly"], None)];
    let g = validate_consent("g1", &["forecast.monthly"], &grants, 1000).unwrap();
    assert_eq!(g.id, "g1");
}

#[test]
fn consent_superset_of_declared_scopes_passes() {
    // 声明 scopes 是请求 scopes 的超集（授权范围 ≥ 实际用途）即可。
    let grants = vec![grant("g1", &["forecast.monthly", "forecast.weekly"], None)];
    validate_consent("g1", &["forecast.weekly"], &grants, 1000).unwrap();
}

#[test]
fn consent_unknown_grant_denied() {
    let grants = vec![grant("g1", &["forecast.monthly"], None)];
    assert_eq!(
        validate_consent("nope", &["forecast.monthly"], &grants, 1000),
        Err(ConsentDeny::NoSuchGrant)
    );
}

#[test]
fn consent_expired_denied() {
    let grants = vec![grant("g1", &["forecast.monthly"], Some(500))];
    assert_eq!(
        validate_consent("g1", &["forecast.monthly"], &grants, 500),
        Err(ConsentDeny::Expired) // 恰在边界即视为过期（<= not_after 拒，fail-closed）
    );
    assert_eq!(
        validate_consent("g1", &["forecast.monthly"], &grants, 499),
        Ok(&grants[0])
    );
}

#[test]
fn consent_scopes_insufficient_denied() {
    let grants = vec![grant("g1", &["forecast.monthly"], None)];
    assert_eq!(
        validate_consent("g1", &["forecast.daily"], &grants, 1000),
        Err(ConsentDeny::ScopesInsufficient)
    );
}

#[test]
fn consent_empty_grants_denies_everything() {
    assert_eq!(
        validate_consent("g1", &["forecast.monthly"], &[], 1000),
        Err(ConsentDeny::NoSuchGrant)
    );
}

#[test]
fn consent_requesting_no_scopes_passes_existing_grant() {
    // 请求侧零 scope：无扩张即无越权（存在有效 grant 即可）。
    let grants = vec![grant("g1", &["forecast.monthly"], None)];
    validate_consent("g1", &[], &grants, 1000).unwrap();
}

// ---------- dispatch_cancel：引擎 cancel 契约对抗性探测 ----------

fn vt_with_call(call: extern "C" fn(RString, RString) -> FfiFuture) -> &'static GenericVtable {
    Box::leak(Box::new(GenericVtable { call }))
}

/// BDD: 引擎未实现 cancel → capabilityMissing 不回归（依赖 deadlineMs 兜底）。
/// Given 引擎 call 对未知 op 报 "unknown op 'cancel'"
/// When  dispatch_cancel
/// Then  capability_missing=true，acknowledged=false，不 panic/不误判为成功
#[tokio::test(flavor = "current_thread")]
async fn given_engine_without_cancel_when_dispatch_then_capability_missing() {
    extern "C" fn call(_op: RString, _args: RString) -> FfiFuture {
        ready_err("mini-predict: unknown op 'cancel' (known: run)")
    }
    let d = super::predict::dispatch_cancel(vt_with_call(call), "gt-x").await;
    assert!(
        d.capability_missing,
        "未知 cancel op 须记 capabilityMissing"
    );
    assert!(!d.acknowledged, "未实现的引擎不得回 cancelled:true");
    assert!(!d.timed_out);
}

/// BDD: 引擎实现 cancel → acknowledged（幂等确认）。
#[tokio::test(flavor = "current_thread")]
async fn given_engine_with_cancel_when_dispatch_then_acknowledged() {
    extern "C" fn call(_op: RString, _args: RString) -> FfiFuture {
        ready_ok(br#"{"cancelled":true,"ticket":"gt-x"}"#.to_vec())
    }
    let d = super::predict::dispatch_cancel(vt_with_call(call), "gt-x").await;
    assert!(d.acknowledged, "引擎确认取消");
    assert!(!d.capability_missing);
    assert!(!d.timed_out);
}

/// BDD: 引擎 cancel 永不 ready → 有界 1s 超时（不挂死主响应）。
/// Given cancel future 恒 pending
/// When  dispatch_cancel
/// Then  ≤1s 返回 timed_out=true（独立预算，不阻塞宿主）
#[tokio::test(flavor = "current_thread")]
async fn given_never_ready_cancel_when_dispatch_then_bounded_one_second() {
    extern "C" fn poll(_state: *mut c_void) -> i32 {
        0
    }
    extern "C" fn take(_state: *mut c_void) -> RResult<oj_plugin_ffi::RBytes, RString> {
        RResult::Err(RString::from("not ready"))
    }
    extern "C" fn free(_state: *mut c_void) {}
    extern "C" fn call(_op: RString, _args: RString) -> FfiFuture {
        FfiFuture {
            state: std::ptr::null_mut(),
            poll,
            take,
            free,
        }
    }
    let started = std::time::Instant::now();
    let d = super::predict::dispatch_cancel(vt_with_call(call), "gt-x").await;
    let elapsed = started.elapsed();
    assert!(d.timed_out, "恒 pending 的 cancel 必须有界超时");
    assert!(
        elapsed >= std::time::Duration::from_millis(900),
        "须真等满预算而非立即返回: {elapsed:?}"
    );
    assert!(
        elapsed < std::time::Duration::from_millis(2500),
        "须约 1s 有界，不得挂死: {elapsed:?}"
    );
}
