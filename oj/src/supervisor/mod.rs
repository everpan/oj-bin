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
                let doc = match active {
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

    /// N+1 滚动换代：先替换 0 号槽（停任务闸 → 新槽 Ready 放闸 → 排空旧槽），再逐槽替换 HTTP 槽位，
    /// 最后扩缩容。任意时刻至多 1 个旧槽排空，存活 worker ≤ N+1。
    async fn roll_slots(
        &mut self,
        candidate: &Value,
        next_cfg: &Config,
        new_target: usize,
        caller: Option<(usize, u32)>,
        events_tx: &mpsc::UnboundedSender<SupEvent>,
        events: &mut mpsc::UnboundedReceiver<SupEvent>,
    ) -> Result<Option<WorkerSlot>, String> {
        self.pending_doc = Some(candidate.clone());
        let result = self
            .roll_slots_inner(next_cfg, new_target, caller, events_tx, events)
            .await;
        self.pending_doc = None;
        result
    }

    async fn roll_slots_inner(
        &mut self,
        next_cfg: &Config,
        new_target: usize,
        caller: Option<(usize, u32)>,
        events_tx: &mpsc::UnboundedSender<SupEvent>,
        events: &mut mpsc::UnboundedReceiver<SupEvent>,
    ) -> Result<Option<WorkerSlot>, String> {
        let old_target = self.target_workers;
        let mut held_caller: Option<WorkerSlot> = None;
        let drain_timeout = Duration::from_secs(next_cfg.server.drain_timeout);
        let ready_timeout = Duration::from_secs(next_cfg.server.rollout_timeout);

        // 1. 0 号 Leader 槽：先关任务闸，再拉新槽，新槽放闸后排空旧槽（若为调用方槽则延后）
        if let Some(old0) = self.slots.first_mut().and_then(|s| s.take()) {
            let mut slot0 = Some(old0);
            self.stop_tasks(0, events).await;
            let mut spawned = false;
            for attempt in 1..=3 {
                match self.spawn_slot(0, events_tx).await {
                    Ok(()) => match self.wait_ready(0, events, ready_timeout).await {
                        Ok(()) => {
                            spawned = true;
                            break;
                        }
                        Err(e) => tracing::warn!(attempt, "slot 0 ready failed: {e}"),
                    },
                    Err(e) => tracing::warn!(attempt, "slot 0 spawn failed: {e}"),
                }
            }
            if !spawned {
                if let Some(new) = self.slots[0].take() {
                    self.wait_drain(new, Duration::from_secs(5), events).await;
                }
                self.slots[0] = slot0.take();
                self.open_tasks(0).await;
                return Err("slot 0 failed to restart after 3 attempts".into());
            }
            self.open_tasks(0).await;
            if let Some(old) = slot0.take() {
                if caller == Some((0, old.pid)) {
                    held_caller = Some(old);
                } else {
                    self.wait_drain(old, drain_timeout, events).await;
                }
            }
        } else {
            self.spawn_slot(0, events_tx).await?;
            self.wait_ready(0, events, ready_timeout).await?;
            self.open_tasks(0).await;
        }

        // 2. 扩容：先补齐新增槽位
        for slot in old_target..new_target {
            self.spawn_slot(slot, events_tx).await?;
            self.wait_ready(slot, events, ready_timeout).await?;
        }

        // 3. 逐槽替换剩余 HTTP 槽（调用方槽排最后，先拉新槽 Ready，再排空旧槽，存活 ≤ N+1）
        let common = old_target.min(new_target);
        let mut order: Vec<usize> = (1..common).collect();
        if let Some((cs, _)) = caller
            && cs > 0
            && cs < common
        {
            order.retain(|s| *s != cs);
            order.push(cs);
        }
        for slot in order {
            let old = self.slots[slot].take();
            let mut replaced = false;
            for attempt in 1..=3 {
                match self.spawn_slot(slot, events_tx).await {
                    Ok(()) => match self.wait_ready(slot, events, ready_timeout).await {
                        Ok(()) => {
                            replaced = true;
                            break;
                        }
                        Err(e) => {
                            tracing::warn!(slot, attempt, "slot ready failed: {e}");
                            if let Some(failed) = self.slots.get_mut(slot).and_then(|x| x.take()) {
                                self.wait_drain(failed, Duration::from_secs(5), events)
                                    .await;
                            }
                        }
                    },
                    Err(e) => tracing::warn!(slot, attempt, "slot spawn failed: {e}"),
                }
            }
            if !replaced {
                if let Some(new) = self.slots[slot].take() {
                    self.wait_drain(new, Duration::from_secs(5), events).await;
                }
                self.slots[slot] = old;
                return Err(format!("slot {slot} failed to restart after 3 attempts"));
            }
            if let Some(prev) = old {
                if caller == Some((slot, prev.pid)) {
                    held_caller = Some(prev);
                } else {
                    self.wait_drain(prev, drain_timeout, events).await;
                }
            }
        }

        // 4. 缩容：排空多余槽位
        for slot in (new_target..old_target).rev() {
            if let Some(prev) = self.slots[slot].take() {
                if caller == Some((slot, prev.pid)) {
                    held_caller = Some(prev);
                } else {
                    self.wait_drain(prev, drain_timeout, events).await;
                }
            }
        }
        self.slots.truncate(new_target);
        Ok(held_caller)
    }

    /// 全局写锁 + 段白名单 + CAS 暂存 → 滚动换代 → 提交；失败回滚已替换槽位。
    async fn apply_patch(
        &mut self,
        patch: Vec<(String, Option<Value>)>,
        actor: &str,
        caller: Option<(usize, u32)>,
        force: bool,
        events_tx: &mpsc::UnboundedSender<SupEvent>,
        events: &mut mpsc::UnboundedReceiver<SupEvent>,
    ) -> (u16, Value, Option<WorkerSlot>) {
        let lock = self.global_lock.clone();
        let _guard = match lock.try_lock() {
            Ok(g) => g,
            Err(_) => {
                return (
                    409,
                    Value::String("config rollout in progress".into()),
                    None,
                );
            }
        };
        let diff: (Vec<String>, Vec<String>, Vec<String>);
        let mut staged_rollout_slot: Option<String> = None;
        let (candidate, next_cfg, reported_pending) = if self.dsn_mode {
            // reload_api 触发（patch 为空）：合并 DSN 表里未提交的 staged 段（CLI
            // init/PUT ?wait=0 暂存的），沿用其 rollout_id——换代成功后 commit 清账。
            let mut eff_patch = patch.clone();
            let mut staged_rollout: Option<String> = None;
            if patch.is_empty()
                && let Some(store) = &self.store
            {
                let snap = match store.snapshot().await {
                    Ok(v) => v,
                    Err(e) => return (500, Value::String(e), None),
                };
                staged_rollout = snap.rollout_id.clone();
                if let Some(obj) = snap.pending.as_object() {
                    for (k, v) in obj {
                        eff_patch
                            .push((k.clone(), if v.is_null() { None } else { Some(v.clone()) }));
                    }
                }
            }
            staged_rollout_slot = staged_rollout;
            let dsn_section = self.args.config.as_deref();
            let (cand, cfg) =
                match build_candidate_doc(&self.doc, &eff_patch, &self.config_dir, dsn_section) {
                    Ok(v) => v,
                    Err(e) => return (400, Value::String(e), None),
                };
            // DSN 模式同样按 diff_configs 分类（三清单/unchanged 判定）——否则
            // diff 恒空、一切非 force 写入被 unchanged 短路（Task 9 冒烟抓到）。
            let (old_y, new_y) = match (
                serde_json::from_value::<serde_yaml::Value>(self.doc.clone()),
                serde_json::from_value::<serde_yaml::Value>(cand.clone()),
            ) {
                (Ok(o), Ok(n)) => (o, n),
                (Err(e), _) | (_, Err(e)) => {
                    return (500, Value::String(e.to_string()), None);
                }
            };
            diff = serve_cmd::diff_configs(&old_y, &new_y);
            (cand, cfg, Vec::new())
        } else {
            let yaml_path = self
                .yaml_path
                .clone()
                .unwrap_or_else(|| self.config_dir.join("config.yaml"));
            let LoadedConfig { top, .. } = match load_with_extra(&yaml_path, &self.config_dir) {
                Ok(v) => v,
                Err(e) => return (400, Value::String(format!("reload yaml: {e}")), None),
            };
            let y: serde_yaml::Value = match serde_json::from_value(top.clone()) {
                Ok(v) => v,
                Err(e) => return (500, Value::String(e.to_string()), None),
            };
            let old_y: serde_yaml::Value = match serde_json::from_value(self.doc.clone()) {
                Ok(v) => v,
                Err(e) => return (500, Value::String(e.to_string()), None),
            };
            let mut d = serve_cmd::diff_configs(&old_y, &y);
            // 特权段（platform/fs，自提权封堵红线 v0.1.122 D4 / ojm PR-3）不进本代
            // effective doc：换代候选把这类段回退为当前生效值，纯特权变更则无候选
            // 差异、只推进代际。其余 restart_pending 段（vars/db/...）随换代生效——
            // 「需重启」由滚动换代本身兑现（新 worker 重建 StableState）。
            const PRIVILEGE_SEGS: [&str; 2] = ["platform", "fs"];
            let mut effective = y.clone();
            for seg in d.1.iter().filter(|s| PRIVILEGE_SEGS.contains(&s.as_str())) {
                match old_y.get(seg) {
                    Some(v) => effective[seg.as_str()] = v.clone(),
                    None => {
                        if let Some(obj) = effective.as_mapping_mut() {
                            obj.remove(serde_yaml::Value::from(seg.as_str()));
                        }
                    }
                }
            }
            // 已上报过的 pending 段（盘上值未再变）不再重复报、不算变更——重复触发
            // 归 unchanged，对齐 v1「restart_pending 只报一次，重启才生效」契约。
            d.1.retain(|seg| self.pending_reported.get(seg) != y.get(seg));
            diff = d;
            let ecfg = match load_cfg_from_doc(&effective, &self.config_dir, "reload-effective") {
                Ok(v) => v.config,
                Err(e) => return (400, Value::String(e), None),
            };
            let mut c = ecfg;
            if let Err(e) = serve_cmd::fold_cli_mounts(&mut c, &self.args) {
                return (400, Value::String(e), None);
            }
            let candidate: Value = match serde_json::to_value(&effective) {
                Ok(v) => v,
                Err(e) => return (500, Value::String(e.to_string()), None),
            };
            let reported: Vec<(String, serde_yaml::Value)> = diff
                .1
                .iter()
                .filter_map(|seg| y.get(seg).map(|v| (seg.clone(), v.clone())))
                .collect();
            (candidate, c, reported)
        };
        let unchanged = diff.0.is_empty() && diff.1.is_empty() && diff.2.is_empty();
        if unchanged && !force {
            return (
                200,
                serde_json::json!({
                    "unchanged": true,
                    "generation": self.reload_generation,
                    "applied": [],
                    "restart_pending": [],
                    "kept_listener": [],
                }),
                None,
            );
        }
        if !self.dsn_mode
            && let Err(e) = serve_cmd::admission_gate(&next_cfg)
        {
            return (400, Value::String(e), None);
        }
        let new_target = next_cfg.server.effective_worker_processes();
        let rollout_id = if let Some(store) = &self.store {
            // reload 触发（patch 为空）且已有 staged 账 → 沿用既有 rollout_id，
            // 成功后 commit 清账；否则为本次 patch 新开账。
            match staged_rollout_slot.take() {
                Some(ro) => Some(ro),
                None => match store.stage_sections(None, &patch, actor).await {
                    Ok(ro) => Some(ro),
                    Err(e) => return (409, Value::String(e), None),
                },
            }
        } else {
            None
        };
        let prev_doc = self.doc.clone();
        let prev_cfg = match cfg_from_doc(&prev_doc, &self.config_dir, &self.args, self.dsn_mode) {
            Ok(v) => v,
            Err((c, m)) => return (c, Value::String(m), None),
        };
        let prev_target = self.target_workers;
        // YAML 纯 pending 变更：生效文档无候选差异 → 跳过物理换代（worker 与授权面
        // 保持原样），只推进代际并上报；DSN 模式恒走完整换代。
        let effective_same = !self.dsn_mode && candidate == self.doc;
        let rollout = if effective_same {
            Ok(None)
        } else {
            self.roll_slots(&candidate, &next_cfg, new_target, caller, events_tx, events)
                .await
        };
        let (status, body, held_out) = match rollout {
            Ok(held_caller) => {
                if let (Some(store), Some(ro)) = (&self.store, &rollout_id)
                    && let Err(e) = store.commit_rollout(ro).await
                {
                    return (500, Value::String(e), held_caller);
                }
                for (seg, v) in &reported_pending {
                    self.pending_reported.insert(seg.clone(), v.clone());
                }
                if !effective_same {
                    for slot in self.slots.iter().flatten() {
                        let _ = write_frame(
                            &mut *slot.writer.lock().await,
                            &SupToWorker::Commit {
                                value_doc: candidate.clone(),
                                pending_cleared: true,
                            },
                        )
                        .await;
                    }
                }
                self.previous_doc = Some(prev_doc);
                self.doc = candidate;
                self.cfg = next_cfg;
                self.target_workers = new_target;
                self.reload_generation += 1;
                let forced_empty = force && unchanged;
                (
                    200u16,
                    serde_json::json!({
                        "unchanged": false,
                        "applied": if forced_empty { Vec::<String>::new() } else { diff.0 },
                        "restart_pending": diff.1,
                        "kept_listener": diff.2,
                        "generation": self.reload_generation,
                        "rollout_complete": true,
                        "rollout_id": rollout_id,
                        "workers": new_target,
                    }),
                    held_caller,
                )
            }
            Err(e) => {
                if let Some(store) = &self.store {
                    let _ = store.revert_pending().await;
                }
                self.pending_doc = Some(prev_doc.clone());
                // 回滚换代沿用 caller：调用方槽最后替换、held 返回给 run 循环——
                // 先写响应再排空（曾因 caller=None 截断在途 HTTP 响应）。
                let rollback_held = self
                    .roll_slots(&prev_doc, &prev_cfg, prev_target, caller, events_tx, events)
                    .await;
                self.pending_doc = None;
                (500, Value::String(e), rollback_held.ok().flatten())
            }
        };
        (status, body, held_out)
    }

    /// `_system/config` CRUD 的 supervisor 侧处理（Task 9）。返回 (data, held_caller)：
    /// Apply(wait=true) 走与 reload 触发同一套换代 + held-caller 语义。
    async fn handle_config_op(
        &mut self,
        op: serve::reload::ConfigOp,
        caller: Option<(usize, u32)>,
        events_tx: &mpsc::UnboundedSender<SupEvent>,
        events: &mut mpsc::UnboundedReceiver<SupEvent>,
    ) -> (u16, Value, Option<WorkerSlot>) {
        match op {
            serve::reload::ConfigOp::Get => {
                let red = crate::config_policy::redact_config(&self.doc).doc;
                let pending = if let Some(store) = &self.store {
                    match store.snapshot().await {
                        Ok(v) => v.pending,
                        Err(e) => return (500, Value::String(e), None),
                    }
                } else {
                    Value::Null
                };
                // pending 与 active 同一脱敏口径（评审 Critical：未脱敏 pending 会把
                // 暂存中的明文密钥泄漏给任意认证用户）；墓碑（null）原样保留。
                let staged = pending.as_object().is_some_and(|o| !o.is_empty());
                let redacted_pending = if pending.is_object() {
                    crate::config_policy::redact_config(&pending).doc
                } else {
                    pending
                };
                // sha 对脱敏后 doc 计算（评审：未脱敏 sha = 离线猜密钥 oracle）。
                let sha = {
                    use sha2::{Digest, Sha256};
                    let text = serde_json::to_string(&red).unwrap_or_default();
                    format!("{:x}", Sha256::digest(text.as_bytes()))
                };
                let workers: Vec<Value> = self
                    .slots
                    .iter()
                    .enumerate()
                    .filter_map(|(i, s)| {
                        s.as_ref().map(|s| {
                            serde_json::json!({
                                "worker_index": i,
                                "pid": s.pid,
                                "generation": s.generation
                            })
                        })
                    })
                    .collect();
                (
                    200,
                    serde_json::json!({
                        "doc": red,
                        "pending": redacted_pending,
                        "sha256": sha,
                        "apply_status": if staged { "staged" } else { "idle" },
                        "generation": self.reload_generation,
                        "workers": workers,
                        "leader_status": "ok",
                        "dsn_mode": self.dsn_mode,
                    }),
                    None,
                )
            }
            serve::reload::ConfigOp::Apply {
                patch,
                actor,
                force,
                wait,
            } => {
                // 掩码占位还原（Task 4 契约）：客户端回写含 `******` 的段（GET 脱敏
                // 回文）时，仅 masked_paths 上的占位还原为库存原值，其余拒绝。
                let masked = crate::config_policy::redact_config(&self.doc).masked_paths;
                let mut restored = Vec::with_capacity(patch.len());
                for (sec, val) in patch {
                    match val {
                        Some(v) if v.to_string().contains("******") => {
                            let sec_paths: std::collections::BTreeSet<String> = masked
                                .iter()
                                .filter(|p| p.split('.').next() == Some(sec.as_str()))
                                .cloned()
                                .collect();
                            // 段名包一层：restore 的 masked 路径带完整 `sec.key` 前缀。
                            let stored_sec = self.doc.get(&sec).cloned().unwrap_or(Value::Null);
                            let wrapped_in = serde_json::json!({ sec.clone(): v });
                            let wrapped_stored = serde_json::json!({ sec.clone(): stored_sec });
                            let r = match crate::config_policy::restore_masked_secrets(
                                &wrapped_in,
                                &wrapped_stored,
                                &sec_paths,
                            ) {
                                Ok(v) => v,
                                Err(e) => return (400, Value::String(e), None),
                            };
                            let restored_sec = r.get(&sec).cloned().unwrap_or(Value::Null);
                            restored.push((sec, Some(restored_sec)));
                        }
                        other => restored.push((sec, other)),
                    }
                }
                if !wait {
                    // `?wait=0`：仅 CAS 暂存（HTTP 层返 202），换代由后续 reload 触发
                    // （patch 为空的 POST 会合并 staged 段）或下一次 PUT 同步生效。
                    // 段白名单在暂存口同样生效（评审 #4：禁改段 202 入账后每次
                    // stage 409、reload 400 且不清账 → CAS 卡死到显式 revert）。
                    let dsn_section = self.args.config.as_deref();
                    for (sec, _) in &restored {
                        if let Err(e) =
                            crate::config_policy::validate_writable_section(sec, dsn_section)
                        {
                            return (400, Value::String(e), None);
                        }
                    }
                    let Some(store) = self.store.as_ref() else {
                        return (409, Value::String("staging requires DSN mode".into()), None);
                    };
                    let ro = match store.stage_sections(None, &restored, &actor).await {
                        Ok(v) => v,
                        Err(e) => return (409, Value::String(e), None),
                    };
                    return (
                        202,
                        serde_json::json!({"staged": true, "rollout_id": ro}),
                        None,
                    );
                }
                self.apply_patch(restored, &actor, caller, force, events_tx, events)
                    .await
            }
            serve::reload::ConfigOp::Revert => {
                if let Some(store) = &self.store
                    && let Err(e) = store.revert_pending().await
                {
                    return (500, Value::String(e), None);
                }
                (200, serde_json::json!({"reverted": true}), None)
            }
            serve::reload::ConfigOp::Rollback => {
                let Some(prev) = self.previous_doc.clone() else {
                    return (
                        409,
                        Value::String("no previous doc to roll back to".into()),
                        None,
                    );
                };
                let prev_cfg =
                    match cfg_from_doc(&prev, &self.config_dir, &self.args, self.dsn_mode) {
                        Ok(v) => v,
                        Err((c, m)) => return (c, Value::String(m), None),
                    };
                let target = self.target_workers;
                let held = match self
                    .roll_slots(&prev, &prev_cfg, target, caller, events_tx, events)
                    .await
                {
                    Ok(v) => v,
                    Err(e) => return (500, Value::String(e), None),
                };
                self.doc = prev;
                self.cfg = prev_cfg;
                self.reload_generation += 1;
                // 回写 DSN 表（评审 #5：仅内存回滚会使 value_json 仍是旧值，
                // supervisor 重启"复活"已回滚的配置，GET 与表分叉）。
                if let Some(store) = &self.store {
                    let mut patch: Vec<(String, Option<Value>)> = Vec::new();
                    let cur_obj = self.previous_doc.as_ref().and_then(Value::as_object);
                    if let (Some(cur), Some(prev_obj)) = (cur_obj, self.doc.as_object()) {
                        for (sec, v) in prev_obj {
                            patch.push((sec.clone(), Some(v.clone())));
                        }
                        for (sec, _) in cur {
                            if !prev_obj.contains_key(sec) {
                                patch.push((sec.clone(), None));
                            }
                        }
                    }
                    if !patch.is_empty()
                        && let Ok(ro) = store.stage_sections(None, &patch, "rollback").await
                        && let Err(e) = store.commit_rollout(&ro).await
                    {
                        return (500, Value::String(e), held);
                    }
                }
                (
                    200,
                    serde_json::json!({
                        "rolled_back": true,
                        "generation": self.reload_generation
                    }),
                    held,
                )
            }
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
                    let (status, body, held) = sup
                        .apply_patch(patch, &actor, Some((slot, pid)), force, &tx, &mut rx)
                        .await;
                    // 先回写 ApplyResp 并 flush，再排空调用方旧槽，避免 HTTP 响应被 Drain 截断。
                    let _ = write_frame(
                        &mut *writer.lock().await,
                        &SupToWorker::ApplyResp {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn given_forbidden_or_invalid_patch_when_build_candidate_then_rejected_without_mutating_base() {
        // Given: 已生效文档与禁改段 / 非法类型补丁
        let base = serde_json::json!({"vars": {"A": "1"}});
        let bad_sec = vec![("mounts".into(), Some(serde_json::json!([])))];
        let bad_val = vec![(
            "server".into(),
            Some(serde_json::json!({"port": "not-a-port"})),
        )];
        let reset_vars = vec![("vars".into(), None)];

        // When / Then: 禁改段与非法类型拒绝，base 不变；墓碑移除该段
        assert!(build_candidate_doc(&base, &bad_sec, Path::new("."), None).is_err());
        assert!(build_candidate_doc(&base, &bad_val, Path::new("."), None).is_err());
        let (next, cfg) = build_candidate_doc(&base, &reset_vars, Path::new("."), None).unwrap();
        assert_eq!(base, serde_json::json!({"vars": {"A": "1"}}));
        assert_eq!(next, serde_json::json!({}));
        assert!(cfg.vars.is_empty());
    }

    #[test]
    fn given_supervisor_module_when_check_platform_gates_then_unix_not_compiled_on_windows() {
        // 防护用例：批量替换曾把 #[cfg(unix)] 改成 #[cfg(any(unix, windows))]，
        // 使 Windows 同时编译 unix.rs 与 windows.rs（30 个重复/缺失符号错误）。
        // Windows checkout 默认 CRLF，先归一化换行再断言。
        let src = include_str!("mod.rs").replace("\r\n", "\n");
        let src = src.as_str();
        assert!(src.contains("#[cfg(unix)]\npub mod unix;"));
        assert!(src.contains("#[cfg(windows)]\npub mod windows;"));
        assert!(src.contains("#[cfg(unix)]\nuse unix as plat;"));
        assert!(src.contains("#[cfg(windows)]\nuse windows as plat;"));
        assert!(src.contains("#[cfg(not(any(unix, windows)))]\npub async fn run"));
    }

    #[test]
    fn given_supervisor_module_when_waiting_events_then_no_try_recv_erases_idle_to_none() {
        // 防护用例（U11 定稿形态）：事件等待只用阻塞 recv——旧版 tick 臂曾用
        // try_recv 后直接 .ok() 把通道空闲（Empty）抹成 None → 命中 `None => break`
        // → 空闲 2s 静默停机。needle 逐段拼接，避免 include_str 自匹配本用例源码。
        let src = include_str!("mod.rs").replace("\r\n", "\n");
        let banned = format!("rx.{}().{}()", "try_recv", "ok");
        assert!(
            !src.contains(&banned),
            "事件等待禁止 try_recv + .ok()（把空闲抹成 None = 空闲即停机回归）"
        );
    }
}
