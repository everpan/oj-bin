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
use crate::supervisor::unix;
use crate::tasks::Tasking;
use only_js::bridge::reload_bridge::ReloadOutcome;

pub fn is_supervised_worker() -> bool {
    std::env::var_os("OJ_SUPERVISOR_FD").is_some()
}

pub async fn run_worker(a: ServeArgs) -> Result<(), String> {
    let raw_fd: i32 = std::env::var("OJ_SUPERVISOR_FD")
        .map_err(|_| "missing OJ_SUPERVISOR_FD".to_string())?
        .parse()
        .map_err(|e| format!("invalid OJ_SUPERVISOR_FD: {e}"))?;
    let std_ctrl = unix::adopt_control_fd(raw_fd).map_err(|e| format!("adopt ctrl fd: {e}"))?;
    let mut ctrl = unix::to_std_stream(std_ctrl).map_err(|e| format!("tokio ctrl: {e}"))?;

    let init: SupToWorker = read_frame(&mut ctrl)
        .await
        .map_err(|e| format!("read supervisor init: {e}"))?;
    let SupToWorker::Init {
        listen_fd,
        worker_index,
        generation,
        dsn_mode,
        config_dir,
        top,
    } = init
    else {
        return Err("first supervisor frame must be init".into());
    };
    let listener = unix::adopt_listen_fd(listen_fd).map_err(|e| format!("adopt listen fd: {e}"))?;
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
    let mut app = App::from_config_as_worker(
        cfg,
        &top,
        &config_dir,
        false,
        &Default::default(),
        None,
        None,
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
            match read_frame::<_, SupToWorker>(&mut ctrl_read).await {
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
                            Ok(ReloadOutcome {
                                generation: body
                                    .get("generation")
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(1),
                                unchanged: false,
                                applied: vec!["*".into()],
                                restart_pending: Vec::new(),
                                kept_listener: Vec::new(),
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
        let executor: only_js::bridge::reload_bridge::ReloadExecutorLike =
            Arc::new(move |_force| {
                let req_id = next_req_exec.fetch_add(1, Ordering::Relaxed);
                let (tx, rx) = std::sync::mpsc::channel();
                pending_exec.lock().unwrap().insert(req_id, tx);
                let handle = tokio::runtime::Handle::current();
                let sent = tokio::task::block_in_place(|| {
                    handle.block_on(async {
                        write_frame(
                            &mut *ctrl_exec.lock().await,
                            &WorkerToSup::Apply {
                                req_id,
                                patch: Vec::new(),
                                actor: "reload_api".into(),
                            },
                        )
                        .await
                    })
                });
                if let Err(e) = sent {
                    pending_exec.lock().unwrap().remove(&req_id);
                    return Err((503, format!("send apply to supervisor: {e}")));
                }
                rx.recv_timeout(rollout_wait)
                    .map_err(|_| (504, "supervisor rollout timed out".into()))?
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
