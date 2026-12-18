//! 父子进程监督者（v0.2.0）：插件无关的 listener 持有者、全局写锁与多槽位滚动换代。

pub mod ipc;
#[cfg(unix)]
pub mod unix;
#[cfg(windows)]
pub mod windows;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use only_js::bridge::DbBackendRegistry;
use only_js::config::{
    Config, ConfigSource, LoadedConfig, load_cfg_from_doc, load_with_extra, resolve_config_source,
};
use serde_json::Value;
use tokio::sync::{Mutex, mpsc};

use crate::args::ServeArgs;
use crate::config_store::ConfigStore;
use crate::serve_cmd;
#[cfg(any(unix, windows))]
mod config_ops;

#[cfg(any(unix, windows))]
mod rollout;

#[cfg(test)]
mod tests;

use ipc::{
    ControlIo, ControlWriter, SupToWorker, WorkerToSup, read_frame, write_frame, writer_arc,
};

#[cfg(unix)]
use unix as plat;
#[cfg(windows)]
use windows as plat;

pub fn should_supervise(config: Option<&str>, config_dir: Option<&Path>) -> Result<bool, String> {
    let src = resolve_config_source_for_boot(config, config_dir)?;
    if std::env::var("OJ_SUPERVISOR").as_deref() == Ok("off") {
        if matches!(src, Some(ConfigSource::Dsn { .. })) {
            return Err(
                "OJ_SUPERVISOR=off is only supported in YAML mode (DSN requires supervisor)".into(),
            );
        }
        return Ok(false);
    }
    Ok(true)
}

fn resolve_config_source_for_boot(
    config: Option<&str>,
    config_dir: Option<&Path>,
) -> Result<Option<ConfigSource>, String> {
    match config {
        Some(raw) => resolve_config_source(raw, config_dir).map(Some),
        None => Ok(None),
    }
}

#[cfg(any(unix, windows))]
pub struct SpawnedTransport {
    pub child: tokio::process::Child,
    pub pid: u32,
    pub ctrl: Option<Box<dyn ControlIo>>,
    #[cfg(unix)]
    pub listen_fd: std::os::fd::RawFd,
    #[cfg(windows)]
    pub pending_pipe: Option<tokio::net::windows::named_pipe::NamedPipeServer>,
    #[cfg(windows)]
    pub listen_socket: usize,
}

#[cfg(any(unix, windows))]
struct WorkerSlot {
    pid: u32,
    generation: u64,
    writer: ControlWriter,
    // 仅经 Drop 关闭 Job Object 句柄以级联回收 worker，从不按名读取（对齐 unix 的 `_job`）。
    #[cfg(windows)]
    _job: windows::JobGuard,
}

#[cfg(any(unix, windows))]
enum SupEvent {
    WorkerReady {
        slot: usize,
        generation: u64,
    },
    WorkerTasksStopped {
        slot: usize,
    },
    WorkerExited {
        slot: usize,
        pid: u32,
    },
    Apply {
        slot: usize,
        pid: u32,
        req_id: u64,
        patch: Vec<(String, Option<Value>)>,
        actor: String,
        force: bool,
        writer: ControlWriter,
    },
    ConfigOp {
        slot: usize,
        pid: u32,
        req_id: u64,
        op: serve::reload::ConfigOp,
        writer: ControlWriter,
    },
    /// 非 Leader worker 的 `/tasks*` 转发到达。
    TasksCall {
        req_id: u64,
        req: Value,
        writer: ControlWriter,
    },
    /// 0 号槽本地执行完毕（supervisor 中继回原 worker）。
    TasksResp {
        req_id: u64,
        status: u16,
        body: Value,
    },
}

#[cfg(any(unix, windows))]
pub struct Supervisor {
    args: ServeArgs,
    config_dir: PathBuf,
    /// YAML 模式下启动时解析出的真实配置文件（`-c` 可能不是 `config.yaml`）；
    /// 热更 diff 必须读同一文件，否则会把别的配置当成"已变更"误触发换代。
    yaml_path: Option<PathBuf>,
    store: Option<ConfigStore>,
    dsn_mode: bool,
    doc: Value,
    cfg: Config,
    listener: tokio::net::TcpListener,
    target_workers: usize,
    slots: Vec<Option<WorkerSlot>>,
    generation: u64,
    pub global_lock: Arc<Mutex<()>>,
    pub previous_doc: Option<Value>,
    pending_doc: Option<Value>,
    /// wait_* 辅助循环收到的非本臂事件统一入队（ConfigOp/TasksCall/Apply/...），
    /// 主循环 FIFO 消费——此前 `Some(_) => {}` 会静默吞掉 boot 窗口期到达的事件。
    pending_events: std::collections::VecDeque<SupEvent>,
    /// `/tasks*` 中继登记：内部 req_id → (原 worker req_id, 原 writer)。
    tasks_relay: std::collections::HashMap<u64, (u64, ControlWriter)>,
    tasks_relay_next: u64,
    /// YAML 模式已上报 restart_pending 的段及其盘上值：重复触发去重（值未再变则归
    /// unchanged），重启（supervisor 进程重启）即清空、pending 生效。
    pending_reported: std::collections::BTreeMap<String, serde_yaml::Value>,
    reload_generation: u64,
    /// 当前生效代 manifests 锁快照（v0.2.8）：apply_patch 锁 diff 的基线；换代成功臂
    /// 与 Rollback 成功臂刷新；崩溃补员漂移接受（spec 裁决 #6，首次 reload 自愈）。
    locks: serve_cmd::LockSnapshot,
}

#[cfg(any(unix, windows))]
impl Supervisor {
    async fn boot(args: ServeArgs) -> Result<Self, String> {
        let source = match args.config.as_deref() {
            Some(raw) => resolve_config_source(raw, args.config_dir.as_deref())?,
            None => {
                let path = only_js::config::find_path(None)?
                    .ok_or_else(|| "no config.yaml found for supervisor boot".to_string())?;
                ConfigSource::File(path)
            }
        };
        let dsn_mode = matches!(source, ConfigSource::Dsn { .. });
        let (store, doc, config_dir, yaml_path) = match source {
            ConfigSource::File(path) => {
                let dir = serve_cmd::config_dir_of(&path);
                let LoadedConfig { top, .. } =
                    load_with_extra(&path, &dir).map_err(|e| format!("load yaml: {e}"))?;
                (None, top, dir, Some(path))
            }
            ConfigSource::Dsn { url, config_dir } => {
                let registry = DbBackendRegistry::builtin();
                let store = ConfigStore::connect(&registry, &url, &config_dir).await?;
                if let Err(e) = store.load_active_doc().await {
                    // "missing-table:" 由 config_store 按多方言 vendor_code 归类
                    // （MySQL 1146 / PG 42P01 / ODBC 42S02 / DM -2106 / SQLite 串）。
                    if e.starts_with("missing-table:") || e.contains("no such table") {
                        store.ensure_schema().await?;
                    } else {
                        return Err(e);
                    }
                }
                let active = store.load_active_doc().await?;
                let mut doc = match active {
                    Some(d) => d,
                    None => {
                        let default_yaml = config_dir.join("config.yaml");
                        let imported = if default_yaml.is_file() {
                            load_with_extra(&default_yaml, &config_dir)
                                .map_err(|e| format!("load {}: {e}", default_yaml.display()))?
                        } else {
                            let (_, top, _) = serve_cmd::load_cfg(None, false)
                                .map_err(|e| format!("locate default config.yaml: {e}"))?;
                            LoadedConfig {
                                config: Config::default(),
                                top,
                            }
                        };
                        store.import_if_empty(&imported.top, None, "init").await?;
                        imported.top
                    }
                };
                // platform 转表管理段升级兜底：升级前导入的表无 platform
                // （旧版 LOCAL_ONLY 剥除），本机 yaml 有则播种一份基线——表值优先
                // （已存在即 no-op），保证特权面不随升级静默失效；运行时 doc 仅在
                // 播种/表已有该段时同步补上（写表失败绝不把表里没有的段塞进内存 doc，
                // 避免内存与表分叉）。
                if !doc.as_object().is_some_and(|o| o.contains_key("platform")) {
                    let default_yaml = config_dir.join("config.yaml");
                    let local = std::fs::read_to_string(&default_yaml)
                        .ok()
                        .and_then(|raw| serde_yaml::from_str::<serde_yaml::Value>(&raw).ok())
                        .and_then(|v| v.get("platform").cloned());
                    if let Some(p) = local.and_then(|v| serde_json::to_value(v).ok()) {
                        match store
                            .seed_section_if_absent("platform", &p, "boot-seed")
                            .await
                        {
                            Ok(true) => {
                                eprintln!(
                                    "oj: seeded platform section from local config.yaml (upgrade path)"
                                );
                                if let Some(obj) = doc.as_object_mut() {
                                    obj.insert("platform".to_string(), p);
                                }
                            }
                            Ok(false) => {
                                // 表里已有 platform（并发导入/其他实例已播种）：以表为准。
                                match store.snapshot().await {
                                    Ok(snap) => {
                                        if let Some(existing) = snap.active.get("platform").cloned()
                                            && let Some(obj) = doc.as_object_mut()
                                        {
                                            obj.insert("platform".to_string(), existing);
                                        }
                                    }
                                    Err(e) => tracing::error!(
                                        "platform boot-seed: re-read table failed: {e}"
                                    ),
                                }
                            }
                            Err(e) => {
                                tracing::error!(
                                    "platform boot-seed failed (table unchanged, platform omitted from runtime doc): {e}"
                                );
                            }
                        }
                    }
                }
                (Some(store), doc, config_dir, None)
            }
        };
        let yaml: serde_yaml::Value =
            serde_json::from_value(doc.clone()).map_err(|e| format!("doc to yaml: {e}"))?;
        let mut cfg = load_cfg_from_doc(&yaml, &config_dir, "supervisor")?.config;
        serve_cmd::fold_cli_mounts(&mut cfg, &args)?;
        if let Some(p) = args.cert_path.clone() {
            cfg.server.certificate_path = p;
        }
        if let Some(p) = args.key_path.clone() {
            cfg.server.public_key_path = p;
        }
        if dsn_mode {
            cfg.server.reload_api = true;
        }
        serve_cmd::admission_gate(&cfg)?;
        // manifests 锁基线（v0.2.8，spec 裁决 #2）：resolve 失败 best-effort——空基线
        // → 首次 reload 全量 +name@ver 自愈，不拒启动。
        let lock_baseline = serve_cmd::release_locks(&cfg, &config_dir).unwrap_or_else(|e| {
            eprintln!(
                "warn: oj: lock baseline resolve failed (empty baseline, first reload self-heals): {e}"
            );
            Default::default()
        });
        let addr = format!("{}:{}", cfg.server.host, cfg.server.port)
            .parse::<std::net::SocketAddr>()
            .map_err(|e| format!("invalid listen addr: {e}"))?;
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(|e| format!("bind {addr}: {e}"))?;
        let target_workers = cfg.server.effective_worker_processes();
        #[cfg(unix)]
        unix::init_subreaper();
        Ok(Self {
            args,
            config_dir,
            yaml_path,
            store,
            dsn_mode,
            doc,
            cfg,
            listener,
            target_workers,
            slots: Vec::new(),
            generation: 0,
            global_lock: Arc::new(Mutex::new(())),
            previous_doc: None,
            pending_doc: None,
            pending_events: std::collections::VecDeque::new(),
            tasks_relay: std::collections::HashMap::new(),
            tasks_relay_next: 1,
            pending_reported: std::collections::BTreeMap::new(),
            reload_generation: 0,
            locks: lock_baseline,
        })
    }

    async fn spawn_slot(
        &mut self,
        slot: usize,
        events: &mpsc::UnboundedSender<SupEvent>,
    ) -> Result<(), String> {
        let mut transport = plat::spawn_transport(&self.args, &self.listener)
            .map_err(|e| format!("spawn worker {slot}: {e}"))?;
        let pid = transport.pid;
        #[cfg(windows)]
        if let Some(pipe) = transport.pending_pipe.take() {
            if let Err(e) = pipe.connect().await {
                let _ = transport.child.kill().await;
                return Err(format!("connect worker pipe {slot}: {e}"));
            }
            transport.ctrl = Some(Box::new(pipe));
        }
        self.generation += 1;
        let generation = self.generation;
        let init_doc = self.pending_doc.as_ref().unwrap_or(&self.doc);
        #[cfg(windows)]
        let job = match windows::assign_job(pid) {
            Ok(j) => j,
            Err(e) => {
                let _ = transport.child.kill().await;
                return Err(format!("assign job {pid}: {e}"));
            }
        };
        let init = match plat::make_init(
            &self.listener,
            slot,
            generation,
            self.dsn_mode,
            &self.config_dir,
            init_doc,
            &transport,
            #[cfg(windows)]
            &job,
            #[cfg(unix)]
            &(),
        ) {
            Ok(v) => v,
            Err(e) => {
                let _ = transport.child.kill().await;
                return Err(format!("export listener to slot {slot}: {e}"));
            }
        };
        let mut child = transport.child;
        let mut ctrl = transport.ctrl.take().expect("transport ctrl");
        if let Err(e) = write_frame(&mut *ctrl, &init).await {
            let _ = child.kill().await;
            return Err(format!("send init to slot {slot}: {e}"));
        }
        let (mut rd, wr) = tokio::io::split(ctrl);
        let writer = writer_arc(wr);

        let tx_exit = events.clone();
        tokio::spawn(async move {
            let status = child.wait().await;
            let _ = status;
            let _ = tx_exit.send(SupEvent::WorkerExited { slot, pid });
        });
        let tx_rd = events.clone();
        let rd_writer = writer.clone();
        tokio::spawn(async move {
            loop {
                let frame = read_frame::<_, WorkerToSup>(&mut rd).await;
                match frame {
                    Ok(WorkerToSup::Ready { generation }) => {
                        let _ = tx_rd.send(SupEvent::WorkerReady { slot, generation });
                    }
                    Ok(WorkerToSup::TasksStopped) => {
                        let _ = tx_rd.send(SupEvent::WorkerTasksStopped { slot });
                    }
                    Ok(WorkerToSup::Apply {
                        req_id,
                        patch,
                        actor,
                        force,
                    }) => {
                        let _ = tx_rd.send(SupEvent::Apply {
                            slot,
                            pid,
                            req_id,
                            patch,
                            actor,
                            force,
                            writer: rd_writer.clone(),
                        });
                    }
                    Ok(WorkerToSup::ConfigOp { req_id, op }) => {
                        let sent = tx_rd.send(SupEvent::ConfigOp {
                            slot,
                            pid,
                            req_id,
                            op,
                            writer: rd_writer.clone(),
                        });
                        let _ = sent;
                    }
                    Ok(WorkerToSup::TasksCall { req_id, req }) => {
                        let _ = tx_rd.send(SupEvent::TasksCall {
                            req_id,
                            req,
                            writer: rd_writer.clone(),
                        });
                    }
                    Ok(WorkerToSup::TasksResp {
                        req_id,
                        status,
                        body,
                    }) => {
                        let _ = tx_rd.send(SupEvent::TasksResp {
                            req_id,
                            status,
                            body,
                        });
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });
        while self.slots.len() <= slot {
            self.slots.push(None);
        }
        self.slots[slot] = Some(WorkerSlot {
            pid,
            generation,
            writer,
            #[cfg(windows)]
            _job: job,
        });
        Ok(())
    }

    async fn wait_ready(
        &mut self,
        slot: usize,
        events: &mut mpsc::UnboundedReceiver<SupEvent>,
        timeout: Duration,
    ) -> Result<(), String> {
        let expected_gen = self.slots[slot].as_ref().map(|s| s.generation).unwrap_or(0);
        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => return Err(format!("slot {slot} not Ready within {timeout:?}")),
                ev = events.recv() => match ev {
                    Some(SupEvent::WorkerReady { slot: s, generation }) if s == slot && generation == expected_gen => return Ok(()),
                    Some(SupEvent::WorkerExited { slot: s, .. }) if s == slot => return Err(format!("slot {slot} exited before Ready")),
                    Some(other) => self.pending_events.push_back(other),
                    None => return Err("event channel closed".into()),
                }
            }
        }
    }

    async fn stop_tasks(&mut self, slot: usize, events: &mut mpsc::UnboundedReceiver<SupEvent>) {
        let Some(old) = self.slots.get(slot).and_then(|s| s.as_ref()) else {
            return;
        };
        let pid = old.pid;
        let _ = write_frame(&mut *old.writer.lock().await, &SupToWorker::StopTasks).await;
        let deadline = tokio::time::sleep(Duration::from_secs(10));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => break,
                ev = events.recv() => match ev {
                    Some(SupEvent::WorkerTasksStopped { slot: s }) if s == slot => break,
                    Some(SupEvent::WorkerExited { slot: s, pid: p }) if s == slot && p == pid => break,
                    Some(other) => self.pending_events.push_back(other),
                    None => break,
                }
            }
        }
        if let Some(cur) = self.slots.get(slot).and_then(|s| s.as_ref())
            && cur.pid == pid
        {
            let _ = write_frame(&mut *cur.writer.lock().await, &SupToWorker::OpenTasks).await;
        }
    }

    async fn wait_drain(
        &mut self,
        old: WorkerSlot,
        timeout: Duration,
        events: &mut mpsc::UnboundedReceiver<SupEvent>,
    ) {
        let pid = old.pid;
        let _ = write_frame(&mut *old.writer.lock().await, &SupToWorker::Drain).await;
        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => {
                    plat::kill_pid(pid);
                    break;
                }
                ev = events.recv() => match ev {
                    Some(SupEvent::WorkerExited { pid: p, .. }) if p == pid => break,
                    Some(other) => self.pending_events.push_back(other),
                    None => break,
                }
            }
        }
    }

    /// 崩溃补员（3 次重试，与 roll_slots 同口径）：曾因单次瞬时失败直接 `?`
    /// 退出 supervisor，令整个服务消亡。
    async fn respawn_slot(
        &mut self,
        slot: usize,
        events_tx: &mpsc::UnboundedSender<SupEvent>,
        events: &mut mpsc::UnboundedReceiver<SupEvent>,
    ) -> Result<(), String> {
        // 清槽位：kill 若发生在别的 wait_ready 期间（WorkerExited 被其匹配臂消费），
        // slots[slot] 仍持死槽 → expected_gen 过期 → 重生 worker 的 Ready 永不匹配。
        if let Some(s) = self.slots.get_mut(slot) {
            *s = None;
        }
        let mut last_err = String::new();
        for attempt in 1..=3 {
            if let Err(e) = self.spawn_slot(slot, events_tx).await {
                last_err = format!("spawn: {e}");
                tracing::warn!(attempt, "slot {slot} respawn failed: {e}");
                continue;
            }
            if let Err(e) = self.wait_ready(slot, events, Duration::from_secs(60)).await {
                last_err = format!("ready: {e}");
                tracing::warn!(attempt, "slot {slot} respawn not ready: {e}");
                // 上一 attempt 的子进程已通过 spawn_slot 入槽但未 Ready：先排空，
                // 否则孤儿永久持有共享监听口、以旧 doc 服务、破坏 ≤N+1。
                if let Some(failed) = self.slots.get_mut(slot).and_then(|x| x.take()) {
                    self.wait_drain(failed, Duration::from_secs(5), events)
                        .await;
                }
                continue;
            }
            if slot == 0 {
                self.open_tasks(0).await;
            }
            return Ok(());
        }
        Err(last_err)
    }

    async fn open_tasks(&self, slot: usize) {
        if let Some(s0) = self.slots.get(slot).and_then(|s| s.as_ref()) {
            let _ = write_frame(&mut *s0.writer.lock().await, &SupToWorker::OpenTasks).await;
        }
    }

    async fn shutdown_all(&mut self, events: &mut mpsc::UnboundedReceiver<SupEvent>) {
        let drain = Duration::from_secs(self.cfg.server.drain_timeout);
        let deadline = tokio::time::Instant::now() + drain;
        let mut writers = Vec::new();
        for slot in self.slots.iter().flatten() {
            let w = slot.writer.clone();
            let pid = slot.pid;
            writers.push((w, pid));
        }
        let pids: Vec<u32> = writers.iter().map(|(_, p)| *p).collect();
        for (w, _) in &writers {
            let _ = write_frame(&mut *w.lock().await, &SupToWorker::Drain).await;
        }
        // 有界等全部 worker 退出（提前退完即提前返回，TERM 停机不等满 drain）。
        let mut exited: Vec<u32> = Vec::new();
        while exited.len() < pids.len() && tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(500), events.recv()).await {
                Ok(Some(SupEvent::WorkerExited { pid, .. })) if pids.contains(&pid) => {
                    exited.push(pid);
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {}
            }
        }
        for (_, pid) in writers {
            if !exited.contains(&pid) {
                plat::kill_pid(pid);
            }
        }
    }
}

#[cfg(any(unix, windows))]
fn cfg_from_doc(
    doc: &Value,
    config_dir: &Path,
    args: &ServeArgs,
    dsn_mode: bool,
) -> Result<Config, (u16, String)> {
    let y: serde_yaml::Value =
        serde_json::from_value(doc.clone()).map_err(|e| (500, e.to_string()))?;
    let mut c = load_cfg_from_doc(&y, config_dir, "rollback")
        .map_err(|e| (400, e))?
        .config;
    serve_cmd::fold_cli_mounts(&mut c, args).map_err(|e| (400, e))?;
    if dsn_mode {
        c.server.reload_api = true;
    }
    Ok(c)
}

#[cfg(any(unix, windows))]
pub async fn run(args: ServeArgs) -> Result<(), String> {
    let mut sup = Supervisor::boot(args).await?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    for i in 0..sup.target_workers {
        sup.respawn_slot(i, &tx, &mut rx).await?;
        if i == 0 {
            serve_cmd::daemon_ready::ok();
        }
    }
    let bound = sup.listener.local_addr().map_err(|e| e.to_string())?;
    println!(
        "oj serve listening on http://{bound} (workers={}, supervisor pid={})",
        sup.target_workers,
        std::process::id()
    );
    // SIGTERM 监听器注册一次（systemd/K8s 停机发 TERM：与 SIGINT 同一优雅排空路径）。
    #[cfg(unix)]
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("register SIGTERM handler");
    loop {
        tracing::debug!(pending = sup.pending_events.len(), "sup loop");
        // 事件等待：pending 队列优先，否则阻塞 recv（与 ctrl_c/SIGTERM 竞争）。
        // 空闲 = 阻塞在 recv，进程保持存活（U11：旧版 tick 臂曾把「通道空闲」
        // 误判为关闭而停机——现无 tick，recv 的 None 只来自通道真关闭）。
        let ev = if let Some(queued) = sup.pending_events.pop_front() {
            Some(queued)
        } else if tx.is_closed() {
            eprintln!("oj: supervisor exiting: event channel closed before loop");
            break;
        } else {
            #[cfg(unix)]
            {
                tokio::select! {
                    e = rx.recv() => e,
                    sig = tokio::signal::ctrl_c() => {
                        let _ = sig;
                        eprintln!("oj: supervisor exiting: SIGINT (ctrl-c)");
                        break;
                    }
                    // systemd/K8s 停机发 SIGTERM：与 SIGINT 同一优雅排空路径。
                    _ = sigterm.recv() => {
                        eprintln!("oj: supervisor exiting: SIGTERM (graceful drain)");
                        break;
                    }
                }
            }
            #[cfg(not(unix))]
            {
                tokio::select! {
                    e = rx.recv() => e,
                    sig = tokio::signal::ctrl_c() => {
                        let _ = sig;
                        eprintln!("oj: supervisor exiting: SIGINT (ctrl-c)");
                        break;
                    }
                }
            }
        };
        {
            let ev: Option<SupEvent> = ev;
            match ev {
                Some(SupEvent::WorkerExited { slot, pid }) => {
                    let alive = sup
                        .slots
                        .get(slot)
                        .and_then(|s| s.as_ref())
                        .is_some_and(|s| s.pid == pid);
                    if alive && let Err(e) = sup.respawn_slot(slot, &tx, &mut rx).await {
                        eprintln!("oj: supervisor exiting: worker respawn exhausted: {e}");
                        // 放弃补员也必须清场：存活 worker 仍持共享监听口，带着孤儿退出
                        // 会让 systemd/auto-restart 的下一次起站 bind 失败 → 重启循环。
                        sup.shutdown_all(&mut rx).await;
                        return Err(e);
                    }
                }
                Some(SupEvent::Apply {
                    slot,
                    pid,
                    req_id,
                    patch,
                    actor,
                    force,
                    writer,
                }) => {
                    // 与 ConfigOp::Apply 同一路径：POST 触发 / JS server.reloadConfig
                    // 也落 `reload` 审计流水（此前直调 apply_patch 绕过落痕）。
                    let (status, body, held) = sup
                        .handle_config_op(
                            serve::reload::ConfigOp::Apply {
                                patch,
                                actor,
                                force,
                                wait: true,
                            },
                            Some((slot, pid)),
                            &tx,
                            &mut rx,
                        )
                        .await;
                    // ApplyResp 的 body 即以 applied/restart_pending/kept_listener/generation
                    // （unchanged 另附）为准，与 ConfigOp 响应同形——worker 侧按此解码。
                    let _ = write_frame(
                        &mut *writer.lock().await,
                        &SupToWorker::ApplyResp {
                            req_id,
                            status,
                            body,
                        },
                    )
                    .await;
                    // 先回写 ApplyResp 并 flush，再排空调用方旧槽，避免 HTTP 响应被 Drain 截断。
                    if let Some(c) = held {
                        let timeout = Duration::from_secs(sup.cfg.server.drain_timeout);
                        sup.wait_drain(c, timeout, &mut rx).await;
                    }
                }
                Some(SupEvent::ConfigOp {
                    slot,
                    pid,
                    req_id,
                    op,
                    writer,
                }) => {
                    let (status, body, held) = sup
                        .handle_config_op(op, Some((slot, pid)), &tx, &mut rx)
                        .await;
                    let _ = write_frame(
                        &mut *writer.lock().await,
                        &SupToWorker::ConfigResp {
                            req_id,
                            status,
                            body,
                        },
                    )
                    .await;
                    if let Some(c) = held {
                        let timeout = Duration::from_secs(sup.cfg.server.drain_timeout);
                        sup.wait_drain(c, timeout, &mut rx).await;
                    }
                }
                Some(SupEvent::TasksCall {
                    req_id,
                    req,
                    writer,
                }) => {
                    // 非 Leader 的 /tasks* 转发：登记原路信息 → 0 号槽本地执行。
                    let relay_id = sup.tasks_relay_next;
                    sup.tasks_relay_next += 1;
                    let mut delivered: Option<std::io::Result<()>> = None;
                    if let Some(s0) = sup.slots.first().and_then(|s| s.as_ref()) {
                        let mut call = req;
                        if let Some(o) = call.as_object_mut() {
                            o.insert("req_id".into(), serde_json::json!(relay_id));
                        }
                        delivered = Some(
                            write_frame(
                                &mut *s0.writer.lock().await,
                                &SupToWorker::TasksProxy(call),
                            )
                            .await,
                        );
                    }
                    match delivered {
                        // 写失败（leader 崩溃窗口）/0 号槽缺失 → 立即原路 503（评审：
                        // 否则 tasks_relay 连同原 worker 的 writer 永久泄漏）。
                        None | Some(Err(_)) => {
                            let _ = write_frame(
                                &mut *writer.lock().await,
                                &SupToWorker::TasksResp {
                                    req_id,
                                    status: 503,
                                    body: serde_json::json!({"code": 503, "msg": "leader unavailable", "data": null}),
                                },
                            )
                            .await;
                        }
                        Some(Ok(())) => {
                            sup.tasks_relay.insert(relay_id, (req_id, writer));
                        }
                    }
                }
                Some(SupEvent::TasksResp {
                    req_id,
                    status,
                    body,
                }) => {
                    if let Some((orig_id, orig_writer)) = sup.tasks_relay.remove(&req_id) {
                        let _ = write_frame(
                            &mut *orig_writer.lock().await,
                            &SupToWorker::TasksResp {
                                req_id: orig_id,
                                status,
                                body,
                            },
                        )
                        .await;
                    }
                }
                Some(_) => {}
                // recv() 的 None 只来自事件通道真关闭（worker watcher 全部退场），
                // 此处 break 语义即「无事件源可等」→ 收场退出。
                None => {
                    eprintln!("oj: supervisor exiting: event channel disconnected");
                    break;
                }
            }
        }
    }
    sup.shutdown_all(&mut rx).await;
    Ok(())
}

#[cfg(not(any(unix, windows)))]
pub async fn run(_args: ServeArgs) -> Result<(), String> {
    Err("supervisor is not yet implemented on this platform".into())
}

/// 合并段补丁并做静态全量校验（锁外预检；禁改段与非法类型在此拦截，零 DB 写入）。
pub fn build_candidate_doc(
    base: &Value,
    patch: &[(String, Option<Value>)],
    config_dir: &Path,
    config_dsn_section: Option<&str>,
) -> Result<(Value, Config), String> {
    let mut candidate = base.clone();
    let obj = candidate
        .as_object_mut()
        .ok_or_else(|| "base config doc must be an object".to_string())?;
    for (sec, val) in patch {
        crate::config_policy::validate_writable_section(sec, config_dsn_section)?;
        match val {
            Some(v) => {
                obj.insert(sec.clone(), v.clone());
            }
            None => {
                obj.remove(sec);
            }
        }
    }
    let yaml: serde_yaml::Value =
        serde_json::from_value(candidate.clone()).map_err(|e| format!("candidate to yaml: {e}"))?;
    let cfg = load_cfg_from_doc(&yaml, config_dir, "candidate")?.config;
    Ok((candidate, cfg))
}
