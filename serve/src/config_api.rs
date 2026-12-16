//! `_system/config` CRUD 的 HTTP 面（v0.2.3 自 reload.rs 拆出）：
//! GET（摘要 + 元数据读门禁）/ PUT / DELETE / POST（trigger + revert/rollback）/
//! GET `_system/config/audit`（服务端审计查询），及 superadmin 写门禁与
//! ConfigOp→supervisor 通道信封。状态与通道契约在 [`crate::reload`]。

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::Request;
use axum::http::HeaderMap;
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::Value;

use crate::reload::{ConfigOp, ReloadOutcome, ReloadState, is_loopback};

/// `_system/config` GET（摘要）/ POST（触发热更）。
pub(crate) async fn handle_config(
    rs: Arc<ReloadState>,
    addr: SocketAddr,
    req: Request<Body>,
    _path: &str,
) -> Response<Body> {
    if !rs.enabled() {
        return StatusCode::NOT_FOUND.into_response();
    }
    // 守卫：auth 配置 → Bearer 验签；未配 → 仅回环。
    match rs.auth_guard() {
        Some(g) => {
            let headers: &HeaderMap = req.headers();
            let authorization = headers
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok());
            match g.verify(
                "/_system/config",
                req.method().as_str(),
                authorization,
                None,
            ) {
                Ok(_) => {}
                Err(msg) => {
                    return (StatusCode::UNAUTHORIZED, Json(Value::String(msg))).into_response();
                }
            }
        }
        None => {
            if !is_loopback(addr) {
                return (
                    StatusCode::FORBIDDEN,
                    Json(Value::String(
                        "reload_api requires loopback or auth".to_string(),
                    )),
                )
                    .into_response();
            }
        }
    }

    match *req.method() {
        Method::GET => {
            // 认证门禁（Task 10 契约）：匿名（即使 anonymous_paths 命中）→ 401；
            // auth 未配 → 回环放行（v1 运维兼容）。
            let mut user: Option<Value> = None;
            match rs.auth_guard() {
                Some(g) => {
                    let authz = req
                        .headers()
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok());
                    let vr = g.verify("/_system/config", "GET", authz, Some(&headers_json(&req)));
                    match vr {
                        Ok(Some(u)) => user = Some(u),
                        Ok(None) => {
                            return envelope_status(
                                StatusCode::UNAUTHORIZED,
                                401,
                                "authentication required",
                            );
                        }
                        Err(msg) => {
                            return (StatusCode::UNAUTHORIZED, Json(Value::String(msg)))
                                .into_response();
                        }
                    }
                }
                None => {
                    if !is_loopback(addr) {
                        return (
                            StatusCode::FORBIDDEN,
                            Json(Value::String(
                                "reload_api requires loopback or auth".to_string(),
                            )),
                        )
                            .into_response();
                    }
                }
            }
            // DSN 模式 + 通道就绪 → supervisor 全量摘要（脱敏 doc + 元数据）；
            // 否则保持 v1 本地摘要（YAML 单进程语义）。
            if rs.dsn_mode() && rs.config_channel_ready().await {
                // 元数据读门禁（v0.2.3）：workers pid / leader_status 等进程拓扑
                // 仅 superadmin 可见——普通认证用户字段省略（BDD 允许 403 或省略；
                // 省略保住页面非 superadmin 只读视图），doc/pending 已在 supervisor
                // 侧按三层脱敏返回。
                let is_super = match rs.auth_guard() {
                    Some(_) => user.as_ref().is_some_and(is_superadmin),
                    None => true, // 回环运维自举
                };
                let mut v = match channel_value(&rs, ConfigOp::Get).await {
                    Ok(v) => v,
                    Err(resp) => return *resp,
                };
                if !is_super && let Some(obj) = v.as_object_mut() {
                    obj.remove("workers");
                    obj.remove("leader_status");
                    // platform 特权面拓扑（表管理段）不对非 superadmin 暴露——active 与
                    // pending（暂存态同口径）一并摘除。
                    for key in ["doc", "pending"] {
                        if let Some(sec_obj) = obj.get_mut(key).and_then(|d| d.as_object_mut()) {
                            sec_obj.remove("platform");
                        }
                    }
                }
                return Json(serde_json::json!({"code": 0, "msg": "ok", "data": v}))
                    .into_response();
            }
            Json(rs.local_summary().await).into_response()
        }
        Method::PUT => {
            // 写门禁（401/403 先于任何通道写，防 DB 副作用）。
            let sub = match gate_superadmin(&rs, addr, &req) {
                Ok(a) => a,
                Err(resp) => return *resp,
            };
            if !rs.dsn_mode() {
                // YAML 直写恒 409：YAML 模式经 POST 触发（diff 盘上文件）。
                return (
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({
                        "code": 409,
                        "msg": "direct config writes require DSN mode (yaml uses POST trigger)",
                        "data": null
                    })),
                )
                    .into_response();
            }
            // query 在 into_body 消耗 req 前取出（?wait=0 → 暂存即返 202）。
            let wait = query_value(req.uri().query(), "wait")
                .map(|v| v != "0")
                .unwrap_or(true);
            let bytes = match axum::body::to_bytes(req.into_body(), 1 << 20).await {
                Ok(b) => b,
                Err(e) => return bad_request(format!("read body: {e}")),
            };
            let doc: Value = match serde_json::from_slice(&bytes) {
                Ok(v) => v,
                Err(e) => return bad_request(format!("parse body: {e}")),
            };
            let patch = match doc {
                // {"patch": {section: value|null}} —— 显式段补丁；null = 墓碑。
                Value::Object(ref o) if o.contains_key("patch") => {
                    match doc.get("patch").and_then(|p| p.as_object()) {
                        Some(obj) => obj
                            .iter()
                            .map(|(k, v)| {
                                (k.clone(), if v.is_null() { None } else { Some(v.clone()) })
                            })
                            .collect(),
                        None => return bad_request("\"patch\" must be an object".into()),
                    }
                }
                // 全量（脱敏）doc：按顶层段逐段 upsert（缺段不删除）。
                Value::Object(o) => o.into_iter().map(|(k, v)| (k, Some(v))).collect(),
                _ => return bad_request("body must be a config doc or {\"patch\": {...}}".into()),
            };
            channel_response(
                &rs,
                ConfigOp::Apply {
                    patch,
                    actor: format!("http_put:{sub}"),
                    force: false,
                    wait,
                },
            )
            .await
        }
        Method::DELETE => {
            let sub = match gate_superadmin(&rs, addr, &req) {
                Ok(a) => a,
                Err(resp) => return *resp,
            };
            if !rs.dsn_mode() {
                return (
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({"code": 409, "msg": "deletes require DSN mode", "data": null})),
                )
                    .into_response();
            }
            let section = query_value(req.uri().query(), "section").unwrap_or_default();
            if section.is_empty() {
                return bad_request("missing ?section=<name>".into());
            }
            // 保护段：auth/db/server 重置须显式 confirm=reset-<name>（fail-closed）。
            if matches!(section.as_str(), "auth" | "db" | "server") {
                let want = format!("reset-{section}");
                if query_value(req.uri().query(), "confirm").as_deref() != Some(want.as_str()) {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "code": 400,
                            "msg": format!("protected section \"{section}\" requires confirm={want}"),
                            "data": null
                        })),
                    )
                        .into_response();
                }
            }
            channel_response(
                &rs,
                ConfigOp::Apply {
                    patch: vec![(section, None)],
                    actor: format!("http_delete:{sub}"),
                    force: false,
                    wait: true,
                },
            )
            .await
        }
        Method::POST => {
            let query = req.uri().query();
            // `?revert=1`：清除未提交 pending（superadmin）。
            if query_flag(query, "revert") {
                let sub = match gate_superadmin(&rs, addr, &req) {
                    Ok(a) => a,
                    Err(resp) => return *resp,
                };
                return channel_response(
                    &rs,
                    ConfigOp::Revert {
                        actor: format!("revert:{sub}"),
                    },
                )
                .await;
            }
            // `?rollback=1`：回滚到 supervisor 内存 previous_doc（superadmin）。
            if query_flag(query, "rollback") {
                let sub = match gate_superadmin(&rs, addr, &req) {
                    Ok(a) => a,
                    Err(resp) => return *resp,
                };
                return channel_response(
                    &rs,
                    ConfigOp::Rollback {
                        actor: format!("rollback:{sub}"),
                    },
                )
                .await;
            }
            // 普通 POST 触发（v0.2.2 收紧进 superadmin 门禁）：POST 使盘上/已暂存配置
            // 生效（?force=1 还强制全员换代）——曾仅要求验签，普通用户可在 superadmin
            // ?wait=0 暂存后触发使其生效；触发与写入同权（auth 未配仍回环豁免）。
            if let Err(resp) = gate_superadmin(&rs, addr, &req) {
                return *resp;
            }
            // `?force=1`（v0.1.123）：query 在 `into_body` 消耗 `req` 前取出。
            let force = query_flag(req.uri().query(), "force");
            // 无 body：非空 body 拒收 400（force 不豁免）。
            let body = match axum::body::to_bytes(req.into_body(), 1024).await {
                Ok(b) => b,
                Err(e) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(Value::String(format!("read body: {e}"))),
                    )
                        .into_response();
                }
            };
            if !body.is_empty() {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(Value::String(
                        "reload_api POST must have empty body".to_string(),
                    )),
                )
                    .into_response();
            }
            // 共享处理体（设计稿 §3）：try_lock → executor → outcome 映射收敛在
            // [`ReloadState::trigger`] / [`outcome_response`]，HTTP POST 与 JS
            // `server.reloadConfig`（槽位闭包 → `trigger_sync`）同源——同一把
            // reload_lock、同一 executor 实例，形状/状态码由结构保证逐字对齐。
            // JS 侧经 spawn_blocking 调用（executor 同步闭包，Send+Sync 已成立）；
            // **既定语义**：触发 reload 的 handler 所在 actor 在热更期间被占用
            // （秒级，DB verify + 转译），完成前不归还池。
            match rs.trigger(force).await {
                Ok(outcome) => outcome_response(outcome),
                Err((status, msg)) => (
                    StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                    Json(Value::String(msg)),
                )
                    .into_response(),
            }
        }
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

/// query 布尔解析：`key` 取 `1`/`true`（值不区分大小写）= true；键名精确匹配
/// （HTTP query 惯例），其余值/裸旗（无 `=`）/缺省/无 query = false——未记载的
/// 输入绝不触发特权强制（fail-closed，v0.1.124）。
pub(crate) fn query_flag(query: Option<&str>, key: &str) -> bool {
    query.unwrap_or("").split('&').any(|kv| {
        kv.split_once('=').is_some_and(|(k, v)| {
            k == key && matches!(v.to_ascii_lowercase().as_str(), "1" | "true")
        })
    })
}

/// query 值解析：返回 `key=value` 的 value（首次出现；键名精确匹配）。
fn query_value(query: Option<&str>, key: &str) -> Option<String> {
    query.unwrap_or("").split('&').find_map(|kv| {
        kv.split_once('=')
            .filter(|(k, _)| *k == key)
            .map(|(_, v)| v.to_string())
    })
}

/// 全部请求头 → 小写名 JSON map（与 serve/src/ws.rs:119 同构），供 cookie/CSRF 双提交。
fn headers_json(req: &Request<Body>) -> String {
    serde_json::to_string(
        &req.headers()
            .iter()
            .filter_map(|(k, v)| v.to_str().ok().map(|s| (k.as_str(), s)))
            .collect::<std::collections::HashMap<_, _>>(),
    )
    .unwrap_or_default()
}

fn is_superadmin(user: &Value) -> bool {
    user.get("roles")
        .and_then(|r| r.as_array())
        .is_some_and(|a| a.iter().any(|v| v.as_str() == Some("superadmin")))
}

/// 403 自诊文案（契约显性化）：写门禁按 **JWT payload 顶层 `roles`** 判 superadmin；
/// 生态签发方按「roles 走 DB/资料接口」口径签发时 payload roles 为空/缺失，此文案
/// 让其一眼定位（不必对照宿主源码），并点明签发应经 `jwt.sign` 的 `roles` 参数携带。
fn superadmin_denied_msg(user: &Value) -> String {
    let roles = user
        .get("roles")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    format!(
        "role superadmin required (token payload roles={roles}, expected [\"superadmin\"] in JWT payload; sign via jwt.sign roles)"
    )
}

/// 审计 actor：oj-auth 守卫输出 `{"id","roles",...}`（`id` = JWT `sub` 的映射），
/// 生态守卫可能原样透传 payload（`sub`）——两者都认；缺者按 "unknown" 记
/// （审计宁可粗不可缺行）。
fn actor_of(user: &Value) -> String {
    user.get("id")
        .or_else(|| user.get("sub"))
        .and_then(|s| s.as_str())
        .unwrap_or("unknown")
        .to_string()
}

/// 写门禁（PUT/DELETE/revert/rollback/audit 查询）：auth 已配 → 守卫验签（含 headers）+
/// roles 必含 superadmin（匿名 401、用户 403）；auth 未配 → 仅回环（运维自举）。
/// `Ok(actor)` = 放行并给出操作者 id（JWT `sub`；回环豁免为 "loopback"），供审计落痕；
/// `Err(response)` = 已拦截，任何通道调用都不会发生。
fn gate_superadmin(
    rs: &ReloadState,
    addr: SocketAddr,
    req: &Request<Body>,
) -> Result<String, Box<Response<Body>>> {
    match rs.auth_guard() {
        Some(g) => {
            let authz = req
                .headers()
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok());
            match g.verify(
                "/_system/config",
                req.method().as_str(),
                authz,
                Some(&headers_json(req)),
            ) {
                Err(msg) => Err(Box::new(
                    (StatusCode::UNAUTHORIZED, Json(Value::String(msg))).into_response(),
                )),
                Ok(None) => Err(Box::new(envelope_status(
                    StatusCode::UNAUTHORIZED,
                    401,
                    "superadmin required",
                ))),
                Ok(Some(u)) if !is_superadmin(&u) => Err(Box::new(envelope_status(
                    StatusCode::FORBIDDEN,
                    403,
                    &superadmin_denied_msg(&u),
                ))),
                Ok(Some(u)) => Ok(actor_of(&u)),
            }
        }
        None => {
            if !is_loopback(addr) {
                Err(Box::new(envelope_status(
                    StatusCode::FORBIDDEN,
                    403,
                    "config writes require loopback or auth",
                )))
            } else {
                Ok("loopback".to_string())
            }
        }
    }
}

/// `GET {base}/_system/config/audit`（v0.2.3）：服务端配置审计流水查询（superadmin）。
/// `?limit=N`（1..=1000，缺省 100）。响应 `{code:0,data:[行…]}`，行新→旧。
pub(crate) async fn handle_config_audit(
    rs: Arc<ReloadState>,
    addr: SocketAddr,
    req: Request<Body>,
) -> Response<Body> {
    if !rs.enabled() {
        return StatusCode::NOT_FOUND.into_response();
    }
    if let Err(resp) = gate_superadmin(&rs, addr, &req) {
        return *resp;
    }
    let limit = query_value(req.uri().query(), "limit")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(100);
    channel_response(&rs, ConfigOp::Audit { limit }).await
}

fn envelope_status(status: StatusCode, code: u16, msg: &str) -> Response<Body> {
    (
        status,
        Json(serde_json::json!({"code": code, "msg": msg, "data": null})),
    )
        .into_response()
}

fn bad_request(msg: String) -> Response<Body> {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({"code": 400, "msg": msg, "data": null})),
    )
        .into_response()
}

/// ConfigOp 经通道执行 → `{code,msg,data}` 信封响应。
async fn channel_value(rs: &Arc<ReloadState>, op: ConfigOp) -> Result<Value, Box<Response<Body>>> {
    let ch = rs.config_channel().await;
    let Some(ch) = ch else {
        return Err(Box::new(
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "code": 503,
                    "msg": "supervisor control channel not ready",
                    "data": null
                })),
            )
                .into_response(),
        ));
    };
    match ch.call(op).await {
        Ok(v) => Ok(v),
        Err((st, msg)) => Err(Box::new(
            (
                StatusCode::from_u16(st).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                Json(serde_json::json!({"code": st, "msg": msg, "data": null})),
            )
                .into_response(),
        )),
    }
}

async fn channel_response(rs: &Arc<ReloadState>, op: ConfigOp) -> Response<Body> {
    match channel_value(rs, op).await {
        Ok(v) => Json(serde_json::json!({"code": 0, "msg": "ok", "data": v})).into_response(),
        Err(resp) => *resp,
    }
}

/// outcome → HTTP 响应（唯一映射点；v1 线上行为逐字节不变）：
/// unchanged → `{code:0,msg:"unchanged",generation}`（无三清单）；
/// 其余 → `{code:0,data:{generation,applied,restart_pending,kept_listener}}`。
pub(crate) fn outcome_response(outcome: ReloadOutcome) -> Response<Body> {
    if outcome.unchanged {
        Json(serde_json::json!({
            "code": 0,
            "msg": "unchanged",
            "generation": outcome.generation,
        }))
        .into_response()
    } else {
        Json(serde_json::json!({
            "code": 0,
            "data": {
                "generation": outcome.generation,
                "applied": outcome.applied,
                "restart_pending": outcome.restart_pending,
                "kept_listener": outcome.kept_listener,
            }
        }))
        .into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `force` query 解析口径（v0.1.123）：值 `1`/`true`（不区分大小写）= 强制，
    /// 其余值/缺省/无 query = 未强制；键名精确匹配（大小写敏感）。
    #[test]
    fn query_flag_parses_force_values() {
        assert!(super::query_flag(Some("force=1"), "force"));
        assert!(super::query_flag(Some("force=true"), "force"));
        assert!(super::query_flag(Some("force=TRUE"), "force")); // 值不区分大小写
        assert!(!super::query_flag(Some("FORCE=TRUE"), "force")); // 键名精确匹配
        assert!(!super::query_flag(Some("force=0"), "force"));
        assert!(!super::query_flag(Some("force="), "force"));
        assert!(!super::query_flag(Some("force=yes"), "force"));
        assert!(!super::query_flag(Some("force"), "force")); // 裸旗（无值）= 未强制（v0.1.124 收紧）
        assert!(!super::query_flag(Some("other=1&x=2"), "force"));
        assert!(!super::query_flag(None, "force"));
    }
    /// 403 自诊文案：payload roles 现值 + 期望形态 + 签发通道（契约显性化）。
    #[test]
    fn superadmin_denied_msg_carries_payload_roles_diagnosis() {
        // roles 缺失（生态方「roles 走 DB」口径的典型 payload）
        let msg = superadmin_denied_msg(&serde_json::json!({"id": "1"}));
        assert!(msg.contains("token payload roles=null"), "{msg}");
        assert!(
            msg.contains("expected [\"superadmin\"] in JWT payload"),
            "{msg}"
        );
        assert!(msg.contains("jwt.sign roles"), "{msg}");
        // roles=[]（jwt.sign 缺省）
        let msg = superadmin_denied_msg(&serde_json::json!({"id": "1", "roles": []}));
        assert!(msg.contains("token payload roles=[]"), "{msg}");
        // roles=["user"]（普通业务账号误触写门禁）
        let msg = superadmin_denied_msg(&serde_json::json!({"id": "2", "roles": ["user"]}));
        assert!(msg.contains("token payload roles=[\"user\"]"), "{msg}");
    }
}

// ==== Task 9 BDD：`_system/config` 写门禁（401/403/409/400 先于任何通道写） ====

#[cfg(test)]
mod config_gate_tests {
    use super::*;
    use crate::reload::ConfigChannel;
    use axum::Router;
    use std::path::PathBuf;

    use only_js::bridge::auth::AuthGuard;

    /// 假守卫（oj-auth 同构）：Bearer super → superadmin；Bearer plain → 普通用户；
    /// 其余 → 匿名 Ok(None)；cookie 会话 + 写动词缺 x-csrf-token → Err（401）。
    struct FakeGuard;
    impl AuthGuard for FakeGuard {
        fn verify(
            &self,
            _path: &str,
            method: &str,
            authorization: Option<&str>,
            headers: Option<&str>,
        ) -> Result<Option<Value>, String> {
            let h = headers.unwrap_or("");
            if h.contains(r#""cookie":""#) && method != "GET" && !h.contains("x-csrf-token") {
                return Err("csrf token missing".into());
            }
            match authorization {
                Some("Bearer super") => Ok(Some(
                    serde_json::json!({"id": "1", "roles": ["superadmin"]}),
                )),
                Some("Bearer plain") => Ok(Some(serde_json::json!({"id": "2", "roles": ["user"]}))),
                _ => Ok(None),
            }
        }
    }

    /// 记录通道调用的 mock：门禁拦截 = 零调用（"无 DB 写"断言依据）。
    struct RecordingChannel(std::sync::Mutex<Vec<ConfigOp>>);
    impl ConfigChannel for RecordingChannel {
        fn call(
            &self,
            op: ConfigOp,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, (u16, String)>> + Send>>
        {
            self.0.lock().unwrap().push(op);
            Box::pin(async { Err((500u16, "test channel stub".into())) })
        }
    }

    async fn gated_state() -> (Arc<ReloadState>, Arc<RecordingChannel>) {
        let ch = Arc::new(RecordingChannel(std::sync::Mutex::new(Vec::new())));
        let rs = ReloadState::new(
            Arc::new(Router::new()),
            vec![],
            Some(Arc::new(FakeGuard) as Arc<dyn AuthGuard>),
            true,
            PathBuf::from("config.yaml"),
            None,
            vec![],
        );
        rs.set_dsn_mode(true);
        rs.set_config_channel(ch.clone() as Arc<dyn ConfigChannel>)
            .await;
        (rs, ch)
    }

    fn cfg_req(method: &str, uri: &str, headers: &[(&str, &str)]) -> Request<Body> {
        let mut b = axum::http::Request::builder()
            .method(Method::from_bytes(method.as_bytes()).unwrap())
            .uri(uri);
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        b.body(Body::empty()).unwrap()
    }

    async fn call(rs: &Arc<ReloadState>, req: Request<Body>) -> (axum::http::StatusCode, Value) {
        let addr: SocketAddr = "127.0.0.1:40000".parse().unwrap();
        let resp = handle_config(rs.clone(), addr, req, "/_system/config").await;
        let st = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap_or_default();
        let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (st, v)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn given_anonymous_or_non_superadmin_when_write_then_401_or_403_without_db_write() {
        // Given：带假守卫与记录通道的 DSN 模式 ReloadState
        let (rs, ch) = gated_state().await;

        // When：匿名 PUT / 普通用户 PUT
        let (st_anon, v_anon) = call(&rs, cfg_req("PUT", "/v1/api/_system/config", &[])).await;
        let (st_plain, v_plain) = call(
            &rs,
            cfg_req(
                "PUT",
                "/v1/api/_system/config",
                &[("authorization", "Bearer plain")],
            ),
        )
        .await;

        // Then：匿名 401、非 superadmin 403，通道零调用（无 DB 写）
        assert_eq!(st_anon, StatusCode::UNAUTHORIZED, "{v_anon}");
        assert_eq!(st_plain, StatusCode::FORBIDDEN, "{v_plain}");
        assert!(
            ch.0.lock().unwrap().is_empty(),
            "gate must reject before channel: {:?}",
            ch.0.lock().unwrap()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn given_yaml_mode_when_put_then_409() {
        // Given：YAML 模式（dsn_mode=false）+ superadmin
        let (rs, ch) = gated_state().await;
        rs.set_dsn_mode(false);

        // When：superadmin PUT
        let (st, v) = call(
            &rs,
            cfg_req(
                "PUT",
                "/v1/api/_system/config",
                &[("authorization", "Bearer super")],
            ),
        )
        .await;

        // Then：YAML 直写恒 409，通道零调用
        assert_eq!(st, StatusCode::CONFLICT, "{v}");
        assert!(ch.0.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn given_cookie_session_without_csrf_when_put_then_401() {
        // Given：cookie 会话形态（无 Bearer）
        let (rs, _ch) = gated_state().await;

        // When：cookie 会话 PUT 缺 x-csrf-token（守卫 Err）
        let (st, v) = call(
            &rs,
            cfg_req(
                "PUT",
                "/v1/api/_system/config",
                &[("cookie", "oj_sess=good")],
            ),
        )
        .await;

        // Then：守卫拒绝透传 401
        assert_eq!(st, StatusCode::UNAUTHORIZED, "{v}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn given_reset_auth_without_confirm_when_delete_then_400() {
        // Given：superadmin + 保护段确认契约
        let (rs, ch) = gated_state().await;

        // When：DELETE ?section=auth 无 confirm
        let (st, v) = call(
            &rs,
            cfg_req(
                "DELETE",
                "/v1/api/_system/config?section=auth",
                &[("authorization", "Bearer super")],
            ),
        )
        .await;

        // Then：400（缺 confirm=reset-auth），通道零调用
        assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
        assert!(ch.0.lock().unwrap().is_empty());
    }
}
