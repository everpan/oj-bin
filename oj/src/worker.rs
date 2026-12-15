//! 监督者模式下的 worker 角色（v0.2.0）：继承监听 FD，闭门装配，按父进程指令放闸/排空。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use only_js::config::{Config, load_cfg_from_doc};
use serde_json::Value;

use crate::app::App;
use crate::args::ServeArgs;
use crate::supervisor::ipc::{SupToWorker, WorkerToSup, read_frame, write_frame};
#[cfg(unix)]
use crate::supervisor::unix as plat;
#[cfg(windows)]
use crate::supervisor::windows as plat;
use crate::tasks::Tasking;
use only_js::bridge::reload_bridge::ReloadOutcome;
use tower::util::ServiceExt;

pub fn is_supervised_worker() -> bool {
    plat::is_worker_env()
}

pub async fn run_worker(a: ServeArgs) -> Result<(), String> {
    let mut ctrl = plat::adopt_control().map_err(|e| format!("adopt ctrl: {e}"))?;

    let init: SupToWorker = read_frame(&mut ctrl)
        .await
        .map_err(|e| format!("read supervisor init: {e}"))?;
    let listener = plat::adopt_listener(&init).map_err(|e| format!("adopt listener: {e}"))?;
    let SupToWorker::Init {
        worker_index,
        generation,
        dsn_mode,
        config_dir,
        top,
        ..
    } = init
    else {
        return Err("first supervisor frame must be init".into());
    };
    let config_dir = PathBuf::from(config_dir);
    let (cfg, top) = prepare_config(&a, &top, &config_dir, dsn_mode)?;
    let bound_addr = listener
        .local_addr()
        .map_err(|e| format!("listener local_addr: {e}"))?;
    let base = cfg
        .mounts
        .iter()
        .find_map(|m| m.api.as_ref().map(|_| m.prefix.clone()))
        .unwrap_or_else(|| "/v1/api".into());
    let (dir, _) = cfg
        .mounts
        .iter()
        .find_map(|m| m.api.as_ref().map(|d| (PathBuf::from(d), ())))
        .unwrap_or_else(|| (config_dir.join(".oj-static-only"), ()));
    let prefixes: Vec<String> = cfg
        .mounts
        .iter()
        .filter_map(|m| m.api.as_ref().map(|_| m.prefix.clone()))
        .collect();
    let reload_enabled = cfg.server.reload_api || dsn_mode;
    let tasks_cfg = cfg.tasks.clone();
    let rollout_wait = Duration::from_secs(cfg.server.drain_timeout + 60);

    let module_index = crate::serve_cmd::resolve_module_index(&a)?;
    // JS `server.reloadConfig` 的触发槽：与 HTTP 侧共用同一 supervisor round-trip
    // executor（下方 set），槽空时 op 报 reload not available。
    let reload_slot: Arc<only_js::bridge::reload_bridge::ReloadSlot> =
        Arc::new(std::sync::OnceLock::new());
    let mut app = App::from_config_as_worker(
        cfg,
        &top,
        &config_dir,
        false,
        &Default::default(),
        None,
        Some(reload_slot.clone()),
        module_index,
        worker_index,
    )
    .await?;
    let task_flag = app.tasks_flag();
    let resume = Arc::new(AtomicBool::new(false));
    let tasking = if worker_index == 0 || tasks_cfg.run_on == "all" {
        crate::tasks::assemble_tasking(
            &tasks_cfg,
            &dir,
            app.make_task_bridge(),
            task_flag.clone(),
            resume.clone(),
        )?
    } else {
        Tasking {
            sup: None,
            pool: None,
        }
    };
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let (mut ctrl_read, ctrl_write) = tokio::io::split(ctrl);
    let ctrl_write = Arc::new(tokio::sync::Mutex::new(ctrl_write));
    type ApplyReply = std::sync::mpsc::Sender<Result<ReloadOutcome, (u16, String)>>;
    let pending: Arc<std::sync::Mutex<HashMap<u64, ApplyReply>>> =
        Arc::new(std::sync::Mutex::new(HashMap::new()));
    let next_req = Arc::new(std::sync::atomic::AtomicU64::new(1));
    // `_system/config` CRUD 与 `/tasks*` 代理的挂起表（tokio oneshot，全异步）。
    type ConfigReply = tokio::sync::oneshot::Sender<Result<Value, (u16, String)>>;
    let pending_config: Arc<std::sync::Mutex<HashMap<u64, ConfigReply>>> =
        Arc::new(std::sync::Mutex::new(HashMap::new()));
    let next_config = Arc::new(std::sync::atomic::AtomicU64::new(1));
    type TasksReply = tokio::sync::oneshot::Sender<Result<(u16, Value), (u16, String)>>;
    let pending_tasks: Arc<std::sync::Mutex<HashMap<u64, TasksReply>>> =
        Arc::new(std::sync::Mutex::new(HashMap::new()));
    let next_tasks = Arc::new(std::sync::atomic::AtomicU64::new(1));

    // tasks：Leader（或 run_on=all）本地路由；其余 worker 代理到 0 号槽（Task 9）。
    if let Some(pool) = tasking.pool.clone() {
        let state = app.tasks_api_state(pool.registry.clone(), Some(pool));
        app.merge_router(serve::tasks::tasks_router(&base, state));
    } else if worker_index != 0 {
        let fwd = Arc::new(IpcTasksForward {
            ctrl: ctrl_write.clone(),
            pending: pending_tasks.clone(),
            next: next_tasks.clone(),
            timeout: rollout_wait,
        });
        app.merge_router(serve::tasks::tasks_proxy_router(&base, fwd));
    }

    // 0 号槽本地执行代理请求所需的 tasks 路由材料（ctrl 任务闭包捕获）。
    let tasks_local = tasking.pool.clone().map(|pool| {
        let state = app.tasks_api_state(pool.registry.clone(), Some(pool));
        serve::tasks::tasks_router(&base, state)
    });

    let pending_task = pending.clone();
    let pending_config_task = pending_config.clone();
    let tasks_local_task = tasks_local.clone();
    let ctrl_write_task = ctrl_write.clone();
    let shutdown_task = shutdown_tx.clone();
    let ctrl_task = tokio::spawn(async move {
        loop {
            let f = read_frame::<_, SupToWorker>(&mut ctrl_read).await;
            match f {
                Ok(SupToWorker::OpenTasks) => {
                    resume.store(true, Ordering::SeqCst);
                }
                Ok(SupToWorker::StopTasks) => {
                    resume.store(false, Ordering::SeqCst);
                    let _ = write_frame(
                        &mut *ctrl_write_task.lock().await,
                        &WorkerToSup::TasksStopped,
                    )
                    .await;
                }
                Ok(SupToWorker::ApplyResp {
                    req_id,
                    status,
                    body,
                }) => {
                    if let Some(tx) = pending_task.lock().unwrap().remove(&req_id) {
                        let res = if status == 200 {
                            let strs = |k: &str| {
                                body.get(k)
                                    .and_then(|v| v.as_array())
                                    .map(|arr| {
                                        arr.iter()
                                            .filter_map(|x| x.as_str().map(str::to_string))
                                            .collect()
                                    })
                                    .unwrap_or_default()
                            };
                            Ok(ReloadOutcome {
                                generation: body
                                    .get("generation")
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(1),
                                unchanged: body
                                    .get("unchanged")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false),
                                applied: strs("applied"),
                                restart_pending: strs("restart_pending"),
                                kept_listener: strs("kept_listener"),
                            })
                        } else {
                            Err((
                                status,
                                body.as_str()
                                    .map(str::to_string)
                                    .unwrap_or_else(|| body.to_string()),
                            ))
                        };
                        let _ = tx.send(res);
                    }
                }
                Ok(SupToWorker::Commit { .. }) => {}
                Ok(SupToWorker::ConfigResp {
                    req_id,
                    status,
                    body,
                }) => {
                    if let Some(tx) = pending_config_task.lock().unwrap().remove(&req_id) {
                        let res = if status == 200 {
                            Ok(body)
                        } else {
                            Err((
                                status,
                                body.as_str()
                                    .map(str::to_string)
                                    .unwrap_or_else(|| body.to_string()),
                            ))
                        };
                        let _ = tx.send(res);
                    }
                }
                Ok(SupToWorker::TasksProxy(v)) => {
                    // 仅 0 号槽收到：本地 tasks 路由 oneshot 后原路应答。
                    let req_id = v.get("req_id").and_then(|x| x.as_u64()).unwrap_or(0);
                    let (status, body) = match (
                        &tasks_local_task,
                        v.get("method").and_then(|x| x.as_str()),
                        v.get("path").and_then(|x| x.as_str()),
                    ) {
                        (Some(router), Some(method), Some(path)) => {
                            let body_text = v
                                .get("body")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_string();
                            let builder = axum::http::Request::builder()
                                .method(method)
                                .uri(path)
                                .header("content-type", "application/json");
                            let builder = inject_forwarded_headers(builder, v.get("headers"));
                            let req = builder
                                .body(axum::body::Body::from(body_text))
                                .expect("synthetic tasks request");
                            match router.clone().oneshot(req).await {
                                Ok(resp) => {
                                    let st = resp.status().as_u16();
                                    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
                                        .await
                                        .unwrap_or_default();
                                    let bv: Value =
                                        serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                                    (st, bv)
                                }
                                Err(e) => (
                                    502u16,
                                    serde_json::json!({"code": 502, "msg": format!("tasks oneshot: {e}"), "data": null}),
                                ),
                            }
                        }
                        _ => (
                            503u16,
                            serde_json::json!({"code": 503, "msg": "tasks router unavailable on leader", "data": null}),
                        ),
                    };
                    let _ = write_frame(
                        &mut *ctrl_write_task.lock().await,
                        &WorkerToSup::TasksResp {
                            req_id,
                            status,
                            body,
                        },
                    )
                    .await;
                }
                Ok(SupToWorker::TasksResp {
                    req_id,
                    status,
                    body,
                }) => {
                    if let Some(tx) = pending_tasks.lock().unwrap().remove(&req_id) {
                        let res = if (200..300).contains(&status) {
                            Ok((status, body))
                        } else {
                            Err((
                                status,
                                body.get("msg")
                                    .and_then(|m| m.as_str())
                                    .map(str::to_string)
                                    .unwrap_or_else(|| body.to_string()),
                            ))
                        };
                        let _ = tx.send(res);
                    }
                }
                Ok(SupToWorker::Drain) | Err(_) => {
                    let _ = shutdown_task.send(true);
                    break;
                }
                _ => {}
            }
        }
    });

    let (_bound, h) = if reload_enabled {
        let pending_exec = pending.clone();
        let ctrl_exec = ctrl_write.clone();
        let next_req_exec = next_req.clone();
        let executor: only_js::bridge::reload_bridge::ReloadExecutorLike = Arc::new(move |force| {
            let req_id = next_req_exec.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = std::sync::mpsc::channel();
            pending_exec.lock().unwrap().insert(req_id, tx);
            let handle = tokio::runtime::Handle::current();
            // 本闭包只在阻塞池线程上执行（HTTP trigger / JS op 均经 spawn_blocking）：
            // 阻塞线程可直接 Handle::block_on，无需也不可 block_in_place。
            let sent = handle.block_on(async {
                write_frame(
                    &mut *ctrl_exec.lock().await,
                    &WorkerToSup::Apply {
                        req_id,
                        patch: Vec::new(),
                        actor: "reload_api".into(),
                        force,
                    },
                )
                .await
            });
            if let Err(e) = sent {
                pending_exec.lock().unwrap().remove(&req_id);
                return Err((503, format!("send apply to supervisor: {e}")));
            }
            rx.recv_timeout(rollout_wait)
                .unwrap_or_else(|_| Err((504, "supervisor rollout timed out".into())))
        });
        let rs = serve::reload::ReloadState::new(
            Arc::new(app.router()),
            prefixes,
            app.auth_guard(),
            true,
            // `-c DSN` 时摘要/health 回显必须打码（health 端点匿名可访问，
            // 明文 DSN 泄漏面 > 认证端点），YAML 路径原样。
            PathBuf::from(crate::config_policy::config_display_path(
                a.config.as_deref(),
            )),
            Some(executor),
            Vec::new(),
        );
        // `_system/config` CRUD 通道（Task 9）：DSN 模式下 GET/PUT/DELETE/revert/
        // rollback 经 IPC 帧到 supervisor；YAML 模式 PUT 侧恒 409（无通道也同理）。
        let cfg_channel = Arc::new(WorkerConfigChannel {
            ctrl: ctrl_write.clone(),
            pending: pending_config.clone(),
            next: next_config.clone(),
            timeout: rollout_wait,
        });
        rs.set_dsn_mode(dsn_mode);
        rs.set_config_channel(cfg_channel as Arc<dyn serve::reload::ConfigChannel>)
            .await;
        // JS `server.reloadConfig` 经 trigger_sync 走同一把 reload_lock（legacy 同构）：
        // 同 worker 并发双触发时第二方立即 busy，不会向 supervisor 发出第二个 Apply——
        // 否则 held-caller 排空会孤儿化队列里的后续 Apply（S6 死锁根因）。
        let rs_for_slot = rs.clone();
        let slot_exec: only_js::bridge::reload_bridge::ReloadExecutorLike =
            Arc::new(move |force: bool| rs_for_slot.trigger_sync(force));
        if reload_slot.set(slot_exec).is_err() {
            tracing::warn!("reload slot already set; keeping the first executor");
        }
        app.serve_hot_reload_on(listener, rs, async move {
            let _ = shutdown_rx.changed().await;
        })
        .await?
    } else {
        app.serve_graceful_on(listener, async move {
            let _ = shutdown_rx.changed().await;
        })
        .await?
    };

    if let Err(e) = write_frame(
        &mut *ctrl_write.lock().await,
        &WorkerToSup::Ready { generation },
    )
    .await
    {
        // 父进程可能在 worker 装配完成前已退出（停机竞态），此时直接随控制 EOF 排空退出。
        tracing::debug!("send Ready: {e}");
        let _ = shutdown_tx.send(true);
    }
    h.await.map_err(|e| format!("server task: {e}"))?;
    ctrl_task.abort();

    let pool2 = tasking.pool.clone();
    tokio::task::spawn_blocking(move || {
        if let Some(sup) = tasking.sup {
            sup.shutdown();
        }
        if let Some(p) = pool2 {
            p.shutdown_and_join();
        }
    })
    .await
    .map_err(|e| format!("tasks shutdown: {e}"))?;
    app.drain_mail(std::time::Duration::from_secs(5)).await;
    tracing::info!(worker_index, ?bound_addr, "worker drained and exiting");
    Ok(())
}

fn prepare_config(
    a: &ServeArgs,
    doc: &Value,
    config_dir: &std::path::Path,
    dsn_mode: bool,
) -> Result<(Config, Value), String> {
    let yaml: serde_yaml::Value =
        serde_json::from_value(doc.clone()).map_err(|e| format!("doc to yaml: {e}"))?;
    let loaded = load_cfg_from_doc(&yaml, config_dir, "supervisor-doc")?;
    let mut cfg = loaded.config;
    crate::serve_cmd::fold_cli_mounts(&mut cfg, a)?;
    if let Some(p) = a.cert_path.clone() {
        cfg.server.certificate_path = p;
    }
    if let Some(p) = a.key_path.clone() {
        cfg.server.public_key_path = p;
    }
    if dsn_mode {
        cfg.server.reload_api = true;
    }
    crate::serve_cmd::admission_gate(&cfg)?;
    Ok((cfg, loaded.top))
}

/// 把转发帧里的 headers JSON（小写名 → 值）注入合成请求（评审 #3：丢
/// Authorization/tenant 会使 leader 侧 admitted() 恒 401/400）。
fn inject_forwarded_headers(
    mut builder: axum::http::request::Builder,
    headers: Option<&Value>,
) -> axum::http::request::Builder {
    if let Some(hs) = headers.and_then(|x| x.as_str())
        && let Ok(map) = serde_json::from_str::<HashMap<String, String>>(hs)
    {
        for (k, val) in map {
            builder = builder.header(k.as_str(), val.as_str());
        }
    }
    builder
}

type CtrlWriteHalf =
    Arc<tokio::sync::Mutex<tokio::io::WriteHalf<Box<dyn crate::supervisor::ipc::ControlIo>>>>;
type ConfigReplyMap =
    Arc<std::sync::Mutex<HashMap<u64, tokio::sync::oneshot::Sender<Result<Value, (u16, String)>>>>>;
type TasksReplyMap = Arc<
    std::sync::Mutex<
        HashMap<u64, tokio::sync::oneshot::Sender<Result<(u16, Value), (u16, String)>>>,
    >,
>;

/// `_system/config` CRUD 的 IPC 实现（Task 9）：帧 `WorkerToSup::ConfigOp` →
/// `SupToWorker::ConfigResp`；挂起表 tokio oneshot，等待全程异步（不占 worker 线程）。
struct WorkerConfigChannel {
    ctrl: CtrlWriteHalf,
    pending: ConfigReplyMap,
    next: Arc<std::sync::atomic::AtomicU64>,
    timeout: Duration,
}
impl serve::reload::ConfigChannel for WorkerConfigChannel {
    fn call(
        &self,
        op: serve::reload::ConfigOp,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, (u16, String)>> + Send>>
    {
        let req_id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.pending.lock().unwrap().insert(req_id, tx);
        let ctrl = self.ctrl.clone();
        let pending = self.pending.clone();
        let timeout = self.timeout;
        Box::pin(async move {
            if let Err(e) = write_frame(
                &mut *ctrl.lock().await,
                &WorkerToSup::ConfigOp { req_id, op },
            )
            .await
            {
                pending.lock().unwrap().remove(&req_id);
                return Err((503, format!("send config op to supervisor: {e}")));
            }
            match tokio::time::timeout(timeout, rx).await {
                Ok(Ok(r)) => r,
                Ok(Err(_)) => Err((502, "config op reply dropped".into())),
                Err(_) => Err((504, "supervisor config op timed out".into())),
            }
        })
    }
}

/// 非 Leader `/tasks*` 转发的 IPC 实现：帧 `WorkerToSup::TasksCall` →
/// `SupToWorker::TasksResp`（supervisor 经 0 号槽中继）。
struct IpcTasksForward {
    ctrl: CtrlWriteHalf,
    pending: TasksReplyMap,
    next: Arc<std::sync::atomic::AtomicU64>,
    timeout: Duration,
}
impl serve::tasks::TasksForward for IpcTasksForward {
    fn forward(
        &self,
        method: &str,
        path: &str,
        headers_json: &str,
        body: &str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(u16, Value), (u16, String)>> + Send>,
    > {
        let req_id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.pending.lock().unwrap().insert(req_id, tx);
        let req = serde_json::json!({
            "method": method,
            "path": path,
            "headers": headers_json,
            "body": body,
        });
        let ctrl = self.ctrl.clone();
        let pending = self.pending.clone();
        let timeout = self.timeout;
        Box::pin(async move {
            if let Err(e) = write_frame(
                &mut *ctrl.lock().await,
                &WorkerToSup::TasksCall { req_id, req },
            )
            .await
            {
                pending.lock().unwrap().remove(&req_id);
                return Err((503, format!("send tasks call to supervisor: {e}")));
            }
            match tokio::time::timeout(timeout, rx).await {
                Ok(Ok(r)) => r,
                Ok(Err(_)) => Err((502, "tasks call reply dropped".into())),
                Err(_) => Err((504, "leader tasks call timed out".into())),
            }
        })
    }
}

#[cfg(test)]
mod tasks_proxy_tests {
    use super::*;

    #[test]
    fn given_forwarded_headers_json_when_injected_then_authorization_lands() {
        // Given: 带小写头名的转发 JSON（ws.rs:119 同构）
        let hs = serde_json::json!({
            "headers": r#"{"authorization":"Bearer t1","x-tenant-id":"acme"}"#
        });
        // When: 注入合成请求（headers 字段值 = JSON 串）
        let builder = axum::http::Request::builder().uri("/v1/api/tasks");
        let req = inject_forwarded_headers(builder, hs.get("headers"))
            .body(())
            .unwrap();
        // Then: 头逐字落入请求（leader 侧 admitted() 可验签）
        assert_eq!(req.headers().get("authorization").unwrap(), "Bearer t1");
        assert_eq!(req.headers().get("x-tenant-id").unwrap(), "acme");
    }

    #[test]
    fn given_missing_or_malformed_headers_when_injected_then_no_headers_added() {
        let builder = axum::http::Request::builder().uri("/v1/api/tasks");
        let req = inject_forwarded_headers(builder, None).body(()).unwrap();
        assert!(req.headers().get("authorization").is_none());
        let bad = serde_json::json!({"headers": "not-json"});
        let builder = axum::http::Request::builder().uri("/v1/api/tasks");
        let req2 = inject_forwarded_headers(builder, Some(&bad))
            .body(())
            .unwrap();
        assert!(req2.headers().get("authorization").is_none());
    }
}
