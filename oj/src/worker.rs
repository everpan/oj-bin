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
    if let Some(pool) = tasking.pool.clone() {
        let state = app.tasks_api_state(pool.registry.clone(), Some(pool));
        app.merge_router(serve::tasks::tasks_router(&base, state));
    }

    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let (mut ctrl_read, ctrl_write) = tokio::io::split(ctrl);
    let ctrl_write = Arc::new(tokio::sync::Mutex::new(ctrl_write));
    type ApplyReply = std::sync::mpsc::Sender<Result<ReloadOutcome, (u16, String)>>;
    let pending: Arc<std::sync::Mutex<HashMap<u64, ApplyReply>>> =
        Arc::new(std::sync::Mutex::new(HashMap::new()));
    let next_req = Arc::new(std::sync::atomic::AtomicU64::new(1));
    let pending_task = pending.clone();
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
            PathBuf::from(&a.config.clone().unwrap_or_default()),
            Some(executor),
            Vec::new(),
        );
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
