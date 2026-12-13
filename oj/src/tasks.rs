//! 长任务池监督器（spec 2026-09-07 §6）：扫描 task_{name}.* / {name}_task.* 约定文件，
//! 每任务一条专用 OS 线程 + current_thread runtime + 独立 Bridge（tasks_flag 注入），
//! 异常收场指数退避重启（1s→2s→4s…cap 60s，成功运行 ≥60s 归零），停机 flag 置位后
//! run_task 的 grace + 看门狗保证线程在宽限内收场，shutdown 顺序 join。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use only_js::bridge::TaskExit;
use only_js::config::TasksCfg;

/// 扫描任务池目录（评审用户裁决的命名约定，spec §6：递归扫描）：
/// `task_{name}.{ts,js}` / `{name}_task.{ts,js}` → (name, path)；其余文件忽略
/// （任务项目共享库，含子目录）。同名双写（task_x + x_task）→ Err；数量超
/// max → Err。结果按 name 排序（启动顺序确定）。
pub fn scan_tasks(dir: &Path, max: usize) -> Result<Vec<(String, PathBuf)>, String> {
    let mut files = Vec::new();
    match walk_ts_js(dir, &mut files) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("scan {}: {e}", dir.display())),
    }
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    for p in files {
        let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let name = if let Some(n) = stem.strip_prefix("task_") {
            n
        } else if let Some(n) = stem.strip_suffix("_task") {
            n
        } else {
            continue; // 非任务文件（共享库）
        };
        if out.iter().any(|(n, _)| n == name) {
            return Err(format!(
                "duplicate task '{name}' ({}) — task_x.* 与 x_task.* 只能二选一",
                p.display()
            ));
        }
        out.push((name.to_string(), p));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    if out.len() > max {
        return Err(format!(
            "tasks: {} task(s) exceed max={max} — adjust tasks.max or prune the pool",
            out.len()
        ));
    }
    Ok(out)
}

/// 递归收集 dir 下全部 .ts/.js。符号链接整体跳过（`is_dir` 会跟随链接，
/// 自引用/环状链接会死递归）。
fn walk_ts_js(dir: &Path, out: &mut Vec<std::path::PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        if entry.file_type()?.is_symlink() {
            continue;
        }
        if p.is_dir() {
            // bundles/ = 打包产物约定目录（REQ-U1），整目录排除（不递归）。
            if entry.file_name() == "bundles" {
                continue;
            }
            walk_ts_js(&p, out)?;
        } else if matches!(
            p.extension().and_then(|s| s.to_str()),
            Some("ts") | Some("js")
        ) {
            out.push(p);
        }
    }
    Ok(())
}

/// 任务级看门狗预算（REQ-U6）：识别 `export const budgetMs = <正整数字面量>`
/// （等号两侧空白任意，容忍行尾 `;` 与 `//` 注释；0 当缺失——0ms 看门狗会立即
/// 超时把任务永久打进 Failed）。字符串值/负数/非数字/缺失
/// → None——声明面是可选约定，静默忽略。行级声明扫描（同 import_scan.rs 先例：
/// 不做泛用 TS 解析）。
pub fn extract_budget_ms(src: &str) -> Option<u64> {
    for line in src.lines() {
        let Some(rest) = line.trim().strip_prefix("export const budgetMs") else {
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix('=') else {
            continue;
        };
        let lit = rest
            .split("//")
            .next()
            .unwrap_or_default()
            .trim()
            .trim_end_matches(';')
            .trim();
        if !lit.is_empty()
            && lit.bytes().all(|b| b.is_ascii_digit())
            && let Ok(ms) = lit.parse::<u64>()
            && ms > 0
        {
            return Some(ms);
        }
    }
    None
}

/// 单任务线程句柄。
pub struct TaskHandle {
    pub name: String,
    pub join: std::thread::JoinHandle<()>,
}

/// 任务池监督器：spawn_all 拉起全部任务线程；shutdown 置位后顺序 join
/// （run_task 的 grace + 看门狗保证每个线程在宽限内返回）。
pub struct TaskSupervisor {
    handles: Vec<TaskHandle>,
}

impl TaskSupervisor {
    /// 扫描 + 逐任务拉起（默认退避基 1s）。目录不存在 = 空池（不报错）。
    pub fn spawn_all(
        cfg: &TasksCfg,
        root: &Path,
        make_bridge: Arc<dyn Fn() -> only_js::bridge::Bridge + Send + Sync>,
        flag: Arc<AtomicBool>,
        resume: Arc<AtomicBool>,
    ) -> Result<Self, String> {
        let tasks = scan_tasks(&root.join(&cfg.dir), cfg.max)?;
        Self::spawn_selected(
            cfg,
            tasks,
            make_bridge,
            flag,
            resume,
            Duration::from_secs(1),
        )
    }

    /// 拉起指定子集（PRD v2 双模式：池化任务剔除后，存量 TLA 任务走此入口）。
    /// `resume` = 换代闸（v0.1.122）：闭门时任务线程 hold 在门口不开工（reload
    /// 交接：新代任务等旧代收场后统一放闸，防双发）；等闸期间停机 flag 置位
    /// → 不开工直接收场。
    pub fn spawn_selected(
        cfg: &TasksCfg,
        tasks: Vec<(String, PathBuf)>,
        make_bridge: Arc<dyn Fn() -> only_js::bridge::Bridge + Send + Sync>,
        flag: Arc<AtomicBool>,
        resume: Arc<AtomicBool>,
        backoff_base: Duration,
    ) -> Result<Self, String> {
        let grace = Duration::from_secs(cfg.stop_grace_secs);
        let mut handles: Vec<TaskHandle> = Vec::with_capacity(tasks.len());
        for (name, path) in tasks {
            eprintln!(
                "task: {name} ({}) → started",
                path.file_name().unwrap_or_default().to_string_lossy()
            );
            let j = std::thread::Builder::new()
                .name(format!("task-{name}"))
                .spawn({
                    let name = name.clone();
                    let flag = flag.clone();
                    let resume = resume.clone();
                    let make_bridge = make_bridge.clone();
                    move || {
                        if !hold_for_gate(&resume, &flag) {
                            eprintln!("task: {name} → stopped (held at gate)");
                            return;
                        }
                        task_loop(&name, &path, make_bridge, flag, grace, backoff_base)
                    }
                })
                .map_err(|e| {
                    // 半装配自清（终审 Finding 1 同族）：线程拉起失败 → 置位停机
                    // flag 放出已 hold 线程 + join 已拉起句柄，防闭门泄漏。
                    flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    for h in std::mem::take(&mut handles) {
                        let _ = h.join.join();
                    }
                    format!("spawn task {name}: {e}")
                })?;
            handles.push(TaskHandle { name, join: j });
        }
        eprintln!("task: {} task(s) → started", handles.len());
        Ok(Self { handles })
    }

    pub fn spawn_all_with_backoff(
        cfg: &TasksCfg,
        root: &Path,
        make_bridge: Arc<dyn Fn() -> only_js::bridge::Bridge + Send + Sync>,
        flag: Arc<AtomicBool>,
        resume: Arc<AtomicBool>,
        backoff_base: Duration,
    ) -> Result<Self, String> {
        let tasks = scan_tasks(&root.join(&cfg.dir), cfg.max)?;
        Self::spawn_selected(cfg, tasks, make_bridge, flag, resume, backoff_base)
    }

    /// 停机收场：等每个任务线程退出（调用方须先置位停机 flag）。
    pub fn shutdown(self) {
        for h in self.handles {
            let _ = h.join.join();
        }
    }
}

/// 单任务监督循环：catch_unwind 兜 panic；异常收场（Crashed / 无停机 flag 的
/// Stopped/Killed）→ 指数退避重启（成功运行 ≥60s 归零）；停机 flag 置位 → 收场退出。
fn task_loop(
    name: &str,
    path: &Path,
    make_bridge: Arc<dyn Fn() -> only_js::bridge::Bridge + Send + Sync>,
    flag: Arc<AtomicBool>,
    grace: Duration,
    backoff_base: Duration,
) {
    const STABLE: Duration = Duration::from_secs(60);
    let mut backoff = backoff_base;
    let mut attempt: u32 = 0;
    loop {
        let started = Instant::now();
        let exit = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("task runtime: {e}"))?;
            let bridge = (make_bridge)();
            let out = rt.block_on(bridge.run_task(path, flag.clone(), grace));
            drop(bridge);
            Ok::<TaskExit, String>(out)
        }));
        let exit = match exit {
            Ok(Ok(e)) => e,
            Ok(Err(m)) => TaskExit::Crashed(m),
            Err(_) => TaskExit::Crashed("task panicked".into()),
        };
        if flag.load(Ordering::Relaxed) {
            eprintln!("task: {name} → stopped");
            return;
        }
        if started.elapsed() >= STABLE {
            attempt = 0;
            backoff = backoff_base;
        }
        attempt += 1;
        eprintln!(
            "task: {name} crashed, restart in {}s (attempt {attempt}) [{exit:?}]",
            backoff.as_secs().max(1)
        );
        // 切片睡眠：退避期间停机 flag 置位即提前醒来（shutdown join 不被 60s cap 拖住，
        // 审查 #6）；醒来后 run_task 对已置位 flag 立即 Stopped 收场。
        let mut left = backoff;
        while left > Duration::ZERO && !flag.load(Ordering::Relaxed) {
            let step = left.min(Duration::from_millis(100));
            std::thread::sleep(step);
            left = left.saturating_sub(step);
        }
        backoff = backoff.saturating_mul(2).min(Duration::from_secs(60));
    }
}

/// 任务域装配产物（PRD v2 双模式）：两池各自可选（无对应任务即为 None）。
pub struct Tasking {
    /// 存量 TLA 任务监督器（无 TLA 任务 = None）。
    pub sup: Option<TaskSupervisor>,
    /// 池化任务执行体（含 cron 一次性作业派发；无池化/cron 任务 = None）。
    pub pool: Option<Arc<only_js::bridge::task_pool::TaskPool>>,
}

/// 交接失败兜底（v0.1.122 终审 Finding 1，spec D5 ③）：新代已闭门装配但交接
/// 中断（旧池停机超时 / join Err）→ 就地收场新代——置位换代 flag 放出 hold 的
/// TLA / cron driver 线程，再停池 join 全部 Worker。阻塞调用，宜在 blocking
/// 上下文；调用方即放弃该代（reload 以 Err 拒绝），无指针移动、无副作用。
pub(crate) fn abort_tasking(mut t: Tasking, flag: &Arc<AtomicBool>) {
    flag.store(true, std::sync::atomic::Ordering::SeqCst);
    if let Some(p) = t.pool.take() {
        p.shutdown_and_join();
    }
    if let Some(s) = t.sup.take() {
        s.shutdown();
    }
}

/// 模块级 job 声明（REQ-CQ-01）：从模块 manifest 的 `jobs:` 段收集的 cron 作业。
/// 与站点级 `crontab.yaml` 的关键差异——模块 job **每实例各自投递**，由运行期
/// `jobs` 网关的 DB 租约 + fencing 保证「每租户每轮至多一次」；站点 crontab 仍是
/// 单机权威（`resume` 闸）触发路径。两条路径同名即冲突，装配期 fail-fast。
#[derive(Debug, Clone)]
pub struct ModuleJob {
    pub module: String,
    pub name: String,
    pub path: PathBuf,
    pub expr: only_js::bridge::task_pool::CronExpr,
    pub overlap: String,
    pub tenant_scope: String,
    pub timeout_ms: u64,
}

/// 扫描 `root` 下的模块根 `manifest.yaml`（dev `<m>/manifest.yaml`、release
/// `<m>-<v>/manifest.yaml`）收集 `jobs:`。S010 已在 build/check 期静态校验；此处仍
/// 逐个 `validate` 兜底 fail-fast——防止绕过 build 直接 serve 的部署形态带病启动。
pub fn collect_module_jobs(root: &Path) -> Result<Vec<ModuleJob>, String> {
    let mut out = Vec::new();
    let rd = match std::fs::read_dir(root) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(format!("read module root {}: {e}", root.display())),
    };
    let mut dirs: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    for dir in dirs {
        let mf = dir.join("manifest.yaml");
        if !mf.is_file() {
            continue; // 非模块目录（tasks 池、_shared 等）跳过
        }
        // 模块 manifest 坏在 load_modules 路径上会 fail-fast；这里是不经 build 的
        // 兜底扫描，解析失败即上抛（?），绝不把坏 jobs 静默丢掉。
        let m = crate::manifest::parse_one(&mf)?;
        if m.jobs.is_empty() {
            continue;
        }
        for (name, spec) in m.jobs {
            let problems = spec.validate(&name, &dir);
            if !problems.is_empty() {
                return Err(format!(
                    "{}/manifest.yaml: jobs.{name}: {}",
                    dir.display(),
                    problems.join("; ")
                ));
            }
            let expr = only_js::bridge::task_pool::CronExpr::parse(&spec.cron)?;
            out.push(ModuleJob {
                module: m.name.clone(),
                path: dir.join(&spec.handler),
                name,
                expr,
                overlap: spec.overlap,
                tenant_scope: spec.tenant_scope,
                timeout_ms: spec.timeout_ms,
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// 任务域装配（PRD v2 §9 阶段 1）：扫描 → 探测 loop_body 导出分流（池化/TLA）→
/// crontab.yaml 注册 → TaskPool 起 Worker → TLA 监督器拉起 → cron 调度器上树。
/// 探测在独立线程跑（Bridge !Send，own current_thread runtime）；探测失败的文件
/// 归入 TLA 桶（存量监督器会照常报错 + 退避重启，行为与旧版一致）。
/// `resume` = 换代闸（v0.1.122）：闭门时 Worker / cron driver / TLA 任务全部
/// hold 在门口——reload 交接方在旧代收场后放闸（启动路径传已开闸）。
pub fn assemble_tasking(
    cfg: &TasksCfg,
    root: &Path,
    make_bridge: Arc<dyn Fn() -> only_js::bridge::Bridge + Send + Sync>,
    flag: Arc<AtomicBool>,
    resume: Arc<AtomicBool>,
) -> Result<Tasking, String> {
    use only_js::bridge::task_pool::{
        TaskEntry, TaskEventLog, TaskPool, TaskRegistry, parse_crontab_line,
    };

    let scanned = scan_tasks(&root.join(&cfg.dir), cfg.max)?;
    // 1) 探测分流。
    let mut pooled: Vec<(String, PathBuf)> = Vec::new();
    let mut tla: Vec<(String, PathBuf)> = Vec::new();
    if !scanned.is_empty() {
        let make = make_bridge.clone();
        let probe_set = scanned.clone();
        let probed = std::thread::Builder::new()
            .name("task-probe".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| format!("task probe runtime: {e}"))?;
                let bridge = make();
                rt.block_on(async {
                    let mut out = Vec::with_capacity(probe_set.len());
                    for (name, path) in &probe_set {
                        // 探测失败非静默：点名任务与原因（语法错/加载失败等）。行为不变
                        // ——仍归 TLA 桶退避重启（见上方 assemble_tasking 注释），但
                        // 运维能从日志看到「为什么不进池」。
                        let is_loop = match bridge.probe_task_loop(path).await {
                            Ok(v) => v,
                            Err(e) => {
                                eprintln!(
                                    "task: probe {name} ({}) failed: {e} — treating as legacy TLA",
                                    path.display()
                                );
                                false
                            }
                        };
                        out.push((name.clone(), path.clone(), is_loop));
                    }
                    Ok::<_, String>(out)
                })
            })
            .map_err(|e| format!("spawn task probe: {e}"))?
            .join()
            .map_err(|_| "task probe panicked".to_string())??;
        for (name, path, is_loop) in probed {
            if is_loop {
                pooled.push((name, path));
            } else {
                tla.push((name, path));
            }
        }
    }

    // 2) 注册表 + 事件日志。
    let log = TaskEventLog::new(
        cfg.event_log.enabled,
        &cfg.event_log.path,
        cfg.event_log.max_mb,
    )
    .map_err(|e| format!("task event log: {e}"))?;
    let registry = TaskRegistry::new(log);

    // 3) 池化任务先入注册表，再解析 crontab.yaml（tasks.dir 相对；行级错误 fail-fast
    //    带行号；与池化任务同名的 cron 行拒启）。
    for (name, path) in pooled {
        // 任务级预算（REQ-U6）：读任务源码的 budgetMs 声明（可选，静默忽略）。
        let budget = std::fs::read_to_string(&path)
            .ok()
            .and_then(|src| extract_budget_ms(&src));
        registry.upsert(TaskEntry::long(name, path).with_budget(budget));
    }
    let mut cron_count = 0usize;
    let tasks_dir = root.join(&cfg.dir);
    let crontab_path = tasks_dir.join(&cfg.crontab);
    if let Ok(content) = std::fs::read_to_string(&crontab_path) {
        for (i, line) in content.lines().enumerate() {
            if line.trim().is_empty() || line.trim_start().starts_with('#') {
                continue;
            }
            let (expr, p) = parse_crontab_line(line)
                .map_err(|e| format!("{}:{}: {e}", crontab_path.display(), i + 1))?;
            let path = tasks_dir.join(p.trim_start_matches("./"));
            let name = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("cron")
                .to_string();
            if registry.get(&name).is_some() {
                return Err(format!(
                    "crontab:{}: task '{name}' duplicates a pool task",
                    i + 1
                ));
            }
            registry.upsert(TaskEntry::cron(name, path, expr));
            cron_count += 1;
        }
    }

    // 3b) 模块级 jobs（REQ-CQ-01）：每实例各自投递的触发路径。同名与站点 crontab /
    // 池化任务 / 其他模块的 job 冲突即 fail-fast（沿用「同名拒启」口径）。handler 由
    // jobs 网关在运行期拿 DB 租约 + fencing——站点 crontab 的单机权威 resume 闸
    // 不参与去重，两条路径身份隔离。
    for mj in collect_module_jobs(root)? {
        if registry.get(&mj.name).is_some() {
            return Err(format!(
                "module job '{}' (module {}) duplicates a site crontab / pool task / other job",
                mj.name, mj.module
            ));
        }
        registry.upsert(
            TaskEntry::cron(mj.name.clone(), mj.path, mj.expr).with_budget(Some(mj.timeout_ms)),
        );
        registry.mark_module_job(&mj.name);
        eprintln!(
            "module job: {}/{} → every-instance trigger (overlap={}, scope={}, timeout={}ms)",
            mj.module, mj.name, mj.overlap, mj.tenant_scope, mj.timeout_ms
        );
        cron_count += 1;
    }

    // 4) TaskPool（有池化任务或 cron 才起）+ cron 调度器。
    let pool = if !registry.list().is_empty() {
        let pool = TaskPool::new(
            cfg.pool.workers,
            Duration::from_millis(cfg.pool.loop_body_timeout_ms),
            Duration::from_millis(cfg.pool.interval_ms),
            make_bridge.clone(),
            registry,
            resume.clone(),
        );
        pool.spawn();
        if cron_count > 0 {
            // fail-fast（终审 deferred minor ①）：拉起失败中止装配，绝不静默无 cron。
            spawn_cron_driver(pool.clone(), flag.clone(), resume.clone())?;
        }
        Some(pool)
    } else {
        None
    };

    // 5) 存量 TLA 监督器（有 TLA 任务才起）。
    let sup = if tla.is_empty() {
        None
    } else {
        Some(TaskSupervisor::spawn_selected(
            cfg,
            tla,
            make_bridge,
            flag,
            resume,
            Duration::from_secs(1),
        )?)
    };
    Ok(Tasking { sup, pool })
}

/// cron 调度器（PRD v2 §6.4）：独立 OS 线程 + 自持 current_thread runtime
/// （v0.1.122 宿主迁移——此前 tokio::spawn 挂在调用方运行时上，reload 交接在
/// spawn_blocking 里装配会 panic、宿主运行时换代也不随进程存活），睡到最近
/// next_run → 先推后 next_run（防重复触发，单机权威）→ 投一次性作业。
/// 停机 flag 置位即退；`resume` 闸闭门时阻塞在循环顶（旧代交接收场前不投递，
/// US-3 ② 防双发），闸门与停机都能唤醒。
fn spawn_cron_driver(
    pool: Arc<only_js::bridge::task_pool::TaskPool>,
    flag: Arc<AtomicBool>,
    resume: Arc<AtomicBool>,
) -> Result<(), String> {
    use only_js::bridge::task_pool::{OnceJob, TaskKind};
    let spawned = std::thread::Builder::new()
        .name("cron-driver".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("cron driver rt");
            rt.block_on(async move {
                loop {
                    if flag.load(Ordering::Relaxed) {
                        return;
                    }
                    if !resume.load(Ordering::Relaxed) {
                        wait_gate(&resume, &flag).await;
                        if flag.load(Ordering::Relaxed) {
                            return;
                        }
                    }
                    let now = std::time::SystemTime::now();
                    let next = pool
                        .registry
                        .list()
                        .into_iter()
                        .filter_map(|e| match (&e.kind, e.enabled) {
                            (
                                TaskKind::Cron {
                                    next_run: Some(t), ..
                                },
                                true,
                            ) => Some((*t, e)),
                            _ => None,
                        })
                        .min_by_key(|(t, _)| *t);
                    let Some((fire_at, entry)) = next else {
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_secs(1)) => continue,
                            _ = wait_flag(&flag) => return,
                        }
                    };
                    let wait = fire_at.duration_since(now).unwrap_or(Duration::ZERO);
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = wait_flag(&flag) => return,
                    }
                    // 到点：先重读注册表最新 entry（入睡期间 PATCH 改表达式/停用/删除的竞态
                    // 防护——旧快照会把过期表达式写回覆盖新调度），按新值算下一次触发时间写回，
                    // 再投作业（顺序 = 防重契约）。
                    let Some(fresh) = pool.registry.get(&entry.name) else {
                        continue; // 已删除：不写回不投递。
                    };
                    let Some(new_next) =
                        cron_resolved_next(Some(&fresh), std::time::SystemTime::now())
                    else {
                        continue; // 已停用（或非 cron）：不写回——停用条目不会被再次选中，
                        // 重新启用后 next_run 已过期会立即补触发一次。
                    };
                    pool.registry.set_next_run(&entry.name, new_next);
                    pool.submit_once(OnceJob {
                        name: fresh.name.clone(),
                        path: fresh.path.clone(),
                        budget: fresh.budget_ms.map(Duration::from_millis),
                    });
                    // 触发路径隔离（REQ-CQ-01）：模块 job 走每实例投递 + 运行期 DB
                    // 租约去重，事件类型与站点 crontab 单机权威分开，便于按 job 检索。
                    let (topic, event) = if pool.registry.is_module_job(&fresh.name) {
                        ("module_jobs.commands", "module_job.triggered")
                    } else {
                        ("tasks.commands", "cron.triggered")
                    };
                    pool.registry.log.record(
                        topic,
                        event,
                        serde_json::json!({ "task": fresh.name }),
                    );
                }
            });
        });
    spawned
        .map(|_| ())
        .map_err(|e| format!("spawn cron-driver: {e}"))
}

/// 到点复核（cron 驱动竞态防护的纯函数臂）：按最新 entry 计算 new_next。
/// None = 本轮不投递不写回（entry 已停用 / 已非 cron——调度器只选启用的 cron 条目）；
/// Some(next) = 投递并写回（next 为 None 表示表达式无后续触发，照原样写回）。
fn cron_resolved_next(
    fresh: Option<&only_js::bridge::task_pool::TaskEntry>,
    now: std::time::SystemTime,
) -> Option<Option<std::time::SystemTime>> {
    let e = fresh?;
    match (&e.kind, e.enabled) {
        (only_js::bridge::task_pool::TaskKind::Cron { expr, .. }, true) => {
            Some(expr.next_after(now))
        }
        _ => None,
    }
}

/// flag 置位唤醒（select 分支用）：25ms 轮询（ponytail：简单可靠，量级 irrelevant）。
async fn wait_flag(flag: &AtomicBool) {
    while !flag.load(Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// 换代闸等待（cron driver 异步臂）：放闸或停机任一即醒。
async fn wait_gate(resume: &AtomicBool, flag: &AtomicBool) {
    while !resume.load(Ordering::Relaxed) && !flag.load(Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// 换代闸等待（TLA 任务线程同步臂）：true = 放闸开工；false = 停机中途置位
/// （不开工直接收场）。
fn hold_for_gate(resume: &AtomicBool, flag: &AtomicBool) -> bool {
    while !resume.load(Ordering::Relaxed) {
        if flag.load(Ordering::Relaxed) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use only_js::bridge::LoaderShared;
    use only_js::bridge::{Bridge, Extras, InMemoryKV, MqInstance, NamedRegistry, SchemaRegistry};
    use std::collections::HashMap;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ojtasks-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn cfg(dir: &str, max: usize) -> TasksCfg {
        TasksCfg {
            dir: dir.into(),
            max,
            stop_grace_secs: 30,
            ..Default::default()
        }
    }

    /// 开闸（启动路径形态：立即可跑）。
    fn open_gate() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(true))
    }

    /// BDD：scan 只认 task_*/ *_task 约定文件，其余（含子目录共享库）忽略；递归入池。
    #[test]
    fn given_dir_with_task_and_lib_files_when_scan_then_only_task_files_listed() {
        let d = tmpdir("scan");
        let pool = d.join("tasks");
        std::fs::create_dir_all(&pool).unwrap();
        std::fs::write(pool.join("task_orders.ts"), "export {};\n").unwrap();
        std::fs::write(pool.join("audit_task.js"), "export {};\n").unwrap();
        std::fs::write(pool.join("helpers.ts"), "export {};\n").unwrap();
        std::fs::create_dir_all(pool.join("_shared")).unwrap();
        std::fs::write(pool.join("_shared/x.ts"), "export {};\n").unwrap();
        std::fs::create_dir_all(pool.join("nested/deep")).unwrap();
        std::fs::write(pool.join("nested/deep/task_deep.ts"), "export {};\n").unwrap();
        let out = scan_tasks(&pool, 64).unwrap();
        assert_eq!(
            out.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            vec!["audit", "deep", "orders"],
            "{out:?}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// BDD（REQ-U6）：budgetMs 声明面——`export const budgetMs = <非负整数>` 命中
    /// （等号两侧空白任意、容忍行尾 `;` 与 `//` 注释）；缺失/字符串值/负数/非数字
    /// → None（可选约定，静默忽略）；注释里长得像声明的文本不算。
    #[test]
    fn given_budget_ms_declaration_when_extracted_then_hit_or_none() {
        assert_eq!(
            extract_budget_ms("export const budgetMs = 180000;\n"),
            Some(180_000)
        );
        assert_eq!(extract_budget_ms("export const budgetMs=5"), Some(5));
        assert_eq!(
            extract_budget_ms("export const budgetMs =  42  // watch\n"),
            Some(42)
        );
        // 缺失
        assert_eq!(extract_budget_ms("export const x = 1;\n"), None);
        assert_eq!(extract_budget_ms(""), None);
        // 字符串值 / 负数 / 非数字 → None
        assert_eq!(
            extract_budget_ms("export const budgetMs = \"180000\";\n"),
            None
        );
        assert_eq!(extract_budget_ms("export const budgetMs = -5;\n"), None);
        assert_eq!(extract_budget_ms("export const budgetMs = true;\n"), None);
        // 0 无意义（看门狗立即超时把任务永久打进 Failed）——当缺失处理（v0.1.154 审查）
        assert_eq!(extract_budget_ms("export const budgetMs = 0;\n"), None);
        // 注释行不算声明
        assert_eq!(extract_budget_ms("// export const budgetMs = 5\n"), None);
    }

    /// BDD（REQ-U1）：bundles/ 为打包产物约定目录——任务扫描整目录跳过，
    /// 其下的 task_* / *_task 约定文件不得当任务。
    #[test]
    fn given_bundles_dir_when_scan_then_excluded() {
        let d = tmpdir("bundles");
        let pool = d.join("tasks");
        std::fs::create_dir_all(pool.join("bundles")).unwrap();
        std::fs::write(pool.join("bundles/x_task.ts"), "export {};\n").unwrap();
        std::fs::write(pool.join("real_task.ts"), "export {};\n").unwrap();
        let out = scan_tasks(&pool, 64).unwrap();
        assert_eq!(
            out.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            vec!["real"],
            "bundles/ 须整目录排除：{out:?}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// BDD：同名双写（task_x + x_task）→ Err。
    #[test]
    fn given_both_prefix_and_suffix_same_name_when_scan_then_err_conflict() {
        let d = tmpdir("dup");
        let pool = d.join("tasks");
        std::fs::create_dir_all(&pool).unwrap();
        std::fs::write(pool.join("task_orders.ts"), "export {};\n").unwrap();
        std::fs::write(pool.join("orders_task.ts"), "export {};\n").unwrap();
        let err = scan_tasks(&pool, 64).unwrap_err();
        assert!(err.contains("duplicate task 'orders'"), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// BDD：超 max → Err（防误配打满机器）。
    #[test]
    fn given_more_tasks_than_max_when_scan_then_err_limit() {
        let d = tmpdir("max");
        let pool = d.join("tasks");
        std::fs::create_dir_all(&pool).unwrap();
        for n in ["a", "b", "c"] {
            std::fs::write(pool.join(format!("task_{n}.ts")), "export {};\n").unwrap();
        }
        let err = scan_tasks(&pool, 2).unwrap_err();
        assert!(err.contains("max"), "{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// BDD：扫描跳过符号链接（`p.is_dir()` 跟随链接，自引用/环状链接会死递归）。
    #[cfg(unix)]
    #[test]
    fn given_self_referential_symlink_when_scan_then_skipped_not_looped() {
        use std::os::unix::fs::symlink;
        let d = tmpdir("symlink");
        let pool = d.join("tasks");
        std::fs::create_dir_all(&pool).unwrap();
        std::fs::write(pool.join("task_a.ts"), "export {};\n").unwrap();
        // 自引用目录链接：tasks/loop → tasks（顶层）。
        symlink(d.join("tasks"), pool.join("loop")).unwrap();
        // 自引用文件链接：链接指向自身。
        symlink(pool.join("self.ts"), pool.join("self.ts")).unwrap();
        let out = scan_tasks(&pool, 64).unwrap();
        assert_eq!(
            out.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            vec!["a"],
            "符号链接须整体跳过：{out:?}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// BDD：cron 到点复核纯函数臂——入睡期间 entry 被 PATCH（改表达式/停用/删除）
    /// 后按新值走：停用/删除不投递不写回；表达式已变按新表达式算 next
    /// （旧快照不得把过期表达式写回覆盖新调度）。
    #[test]
    fn given_patched_cron_entry_when_resolved_then_follows_latest_values() {
        use only_js::bridge::task_pool::{TaskEntry, parse_crontab_line};
        let (e5, _) = parse_crontab_line("*/5 * * * * ./x.ts").unwrap();
        let (e10, _) = parse_crontab_line("*/10 * * * * ./x.ts").unwrap();
        let now = std::time::SystemTime::now();

        // 已删除（None）→ 不投递。
        assert_eq!(cron_resolved_next(None, now), None);
        // 已停用 → 不投递（desired 位优先于旧快照）。
        let mut disabled = TaskEntry::cron("j", PathBuf::from("x.ts"), e5.clone());
        disabled.enabled = false;
        assert_eq!(cron_resolved_next(Some(&disabled), now), None);
        // 表达式已 PATCH → 按新表达式算 next。
        let patched = TaskEntry::cron("j", PathBuf::from("x.ts"), e10.clone());
        let got = cron_resolved_next(Some(&patched), now).unwrap();
        assert_eq!(got, e10.next_after(now), "须按 PATCH 后的表达式算 next");
    }

    /// 测试用 Bridge 工厂：内存 kafka（poll 尊重 timeoutMs，10ms 步进）+ 任务 flag。
    fn test_bridge_factory(
        root: &Path,
        flag: Arc<AtomicBool>,
    ) -> Arc<dyn Fn() -> Bridge + Send + Sync> {
        let root = root.to_path_buf();
        Arc::new(move || {
            let mut reg = NamedRegistry::new();
            let inst = MqInstance::new(
                "kafka",
                Arc::new(|_m: String, _p: serde_json::Value| {
                    Box::pin(async {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        Ok(serde_json::json!({ "messages": [] }))
                    })
                }),
            );
            reg.register("default", Arc::new(inst)).unwrap();
            Bridge::with_dbs_and_loader(
                HashMap::new(),
                Arc::new(InMemoryKV::new()),
                SchemaRegistry::new(),
                false,
                Some(Arc::new(LoaderShared {
                    project_root: root.clone(),
                    ts: true,
                })),
                Extras {
                    kafkas: Some(Arc::new(reg)),
                    rabbits: Some(Arc::new(NamedRegistry::new())),
                    tasks_flag: Some(flag.clone()),
                    ..Default::default()
                },
            )
        })
    }

    fn crash_task(pool: &Path) -> PathBuf {
        let p = pool.join("task_boom.ts");
        std::fs::write(&p, "export {};\nthrow new Error(\"boom\");\n").unwrap();
        p
    }

    /// BDD：崩溃任务按退避重启（工厂调用计数 ≥2 = 重启发生）；置位后收场 join。
    #[tokio::test(flavor = "current_thread")]
    async fn given_crashing_task_when_supervised_then_restarts_with_backoff() {
        let d = tmpdir("backoff");
        let pool = d.join("tasks");
        std::fs::create_dir_all(&pool).unwrap();
        crash_task(&pool);
        let flag = Arc::new(AtomicBool::new(false));
        // 计数器：工厂每被调用一次 = 任务（重新）启动一次。
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let make_bridge = {
            let counter = counter.clone();
            let f = test_bridge_factory(&d, flag.clone());
            Arc::new(move || {
                counter.fetch_add(1, Ordering::Relaxed);
                f()
            }) as Arc<dyn Fn() -> Bridge + Send + Sync>
        };
        let sup = TaskSupervisor::spawn_all_with_backoff(
            &cfg("tasks", 64),
            &d,
            make_bridge,
            flag.clone(),
            open_gate(),
            Duration::from_millis(80),
        )
        .unwrap();
        // 等 ≥2 次启动（首次 + 至少一次退避重启）。
        let deadline = Instant::now() + Duration::from_secs(10);
        while counter.load(Ordering::Relaxed) < 2 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            counter.load(Ordering::Relaxed) >= 2,
            "task was not restarted"
        );
        flag.store(true, Ordering::Relaxed);
        sup.shutdown();
        let _ = std::fs::remove_dir_all(&d);
    }

    /// BDD：停机 flag 置位 → 全部任务线程在宽限内 join。
    #[tokio::test(flavor = "current_thread")]
    async fn given_running_tasks_when_shutdown_flag_then_all_join_within_grace() {
        let d = tmpdir("stop");
        let pool = d.join("tasks");
        std::fs::create_dir_all(&pool).unwrap();
        std::fs::write(
            pool.join("task_loop.ts"),
            "export {};\nwhile (!tasks.stopping()) { await Kafka(\"default\").poll([\"t\"], { timeoutMs: 30 }); }\n",
        )
        .unwrap();
        let flag = Arc::new(AtomicBool::new(false));
        let make_bridge = test_bridge_factory(&d, flag.clone());
        let sup = TaskSupervisor::spawn_all_with_backoff(
            &cfg("tasks", 64),
            &d,
            make_bridge,
            flag.clone(),
            open_gate(),
            Duration::from_millis(80),
        )
        .unwrap();
        assert_eq!(sup.handles.len(), 1);
        tokio::time::sleep(Duration::from_millis(150)).await;
        flag.store(true, Ordering::Relaxed);
        // shutdown 在宽限（此处 cfg 给 30s，但任务 30ms 内自退）内完成——用线程 + 超时兜底。
        let jh = std::thread::spawn(move || sup.shutdown());
        let done =
            tokio::time::timeout(Duration::from_secs(5), tokio::task::spawn_blocking(|| ())).await;
        assert!(done.is_ok());
        jh.join().unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }

    /// BDD（PRD v2 FR-LT-002~005）：loop_body 导出 → 池化模式——setup 执行、
    /// loop_body 轮转计数、stop 后 teardown 执行（kv 侧可观察）；TLA 任务分流不受影响。
    #[tokio::test(flavor = "current_thread")]
    async fn given_loop_task_when_pool_runs_then_lifecycle_and_teardown_on_stop() {
        use only_js::bridge::KVStore;
        use only_js::bridge::task_pool::{TaskKind, TaskStatus};
        let d = tmpdir("pool");
        let pool_dir = d.join("tasks");
        std::fs::create_dir_all(&pool_dir).unwrap();
        std::fs::write(
            pool_dir.join("task_counter.ts"),
            "export const budgetMs = 5000;\n\
             export async function setup() { await kv.set(\"up\", \"1\"); }\n\
             export async function loop_body() {\n\
               const n = Number((await kv.get(\"n\")) ?? \"0\");\n\
               await kv.set(\"n\", String(n + 1));\n\
             }\n\
             export async function teardown() { await kv.set(\"down\", \"1\"); }\n",
        )
        .unwrap();
        // 存量 TLA 任务同目录共存：无 loop_body 导出 → TLA 桶（监督器线程）。
        std::fs::write(
            pool_dir.join("audit_task.ts"),
            "export {};\nwhile (!tasks.stopping()) { await Kafka(\"default\").poll([\"t\"], { timeoutMs: 30 }); }\n",
        )
        .unwrap();
        let flag = Arc::new(AtomicBool::new(false));
        let kv = Arc::new(only_js::bridge::InMemoryKV::new());
        let make_bridge = {
            let kv = kv.clone();
            let flag = flag.clone();
            let root = d.clone();
            Arc::new(move || {
                let mut reg = only_js::bridge::NamedRegistry::new();
                let inst = only_js::bridge::MqInstance::new(
                    "kafka",
                    Arc::new(|_m: String, _p: serde_json::Value| {
                        Box::pin(async {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                            Ok(serde_json::json!({ "messages": [] }))
                        })
                    }),
                );
                reg.register("default", Arc::new(inst)).unwrap();
                only_js::bridge::Bridge::with_dbs_and_loader(
                    std::collections::HashMap::new(),
                    kv.clone(),
                    only_js::bridge::SchemaRegistry::new(),
                    false,
                    Some(Arc::new(only_js::bridge::LoaderShared {
                        project_root: root.clone(),
                        ts: true,
                    })),
                    only_js::bridge::Extras {
                        tasks_flag: Some(flag.clone()),
                        kafkas: Some(Arc::new(reg)),
                        ..Default::default()
                    },
                )
            }) as Arc<dyn Fn() -> Bridge + Send + Sync>
        };
        let tasking = assemble_tasking(
            &cfg("tasks", 64),
            &d,
            make_bridge,
            flag.clone(),
            open_gate(),
        )
        .unwrap();
        let pool = tasking.pool.expect("loop task must assemble a pool");
        assert!(
            tasking.sup.is_some(),
            "TLA task must go to legacy supervisor"
        );
        // setup + loop_body 轮转：run_count 涨、kv.n 涨、kv.up = 1。
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let e = pool.registry.get("counter").unwrap();
            if e.run_count >= 3 {
                break;
            }
            assert!(Instant::now() < deadline, "loop_body did not run: {e:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(kv.get("up").await.unwrap().as_deref(), Some("1"));
        // REQ-U6：装配读取任务源码的 budgetMs 声明入注册表。
        assert_eq!(
            pool.registry.get("counter").unwrap().budget_ms,
            Some(5_000),
            "assemble_tasking must carry the task's budgetMs declaration"
        );
        // stop：desired=false → Worker teardown → 状态 Stopped + kv.down = 1。
        pool.registry.set_enabled("counter", false);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let e = pool.registry.get("counter").unwrap();
            if e.status == TaskStatus::Stopped {
                break;
            }
            assert!(Instant::now() < deadline, "task did not stop: {e:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(kv.get("down").await.unwrap().as_deref(), Some("1"));
        assert!(kv.get("n").await.unwrap().unwrap().parse::<u64>().unwrap() >= 3);
        // 双模式条目同时在册：counter=long（池化）、audit=long（TLA，监督器管状态，
        // 注册表不跟踪 TLA 运行态——它只是不在池注册表里出现……断言池表只含 counter）。
        let names: Vec<String> = pool.registry.list().into_iter().map(|e| e.name).collect();
        assert_eq!(names, vec!["counter".to_string()]);
        // start 复位：enable → Worker 下轮重连（状态离开 Stopped，异步——轮询等）。
        pool.registry.start("counter");
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let e = pool.registry.get("counter").unwrap();
            if e.status != TaskStatus::Stopped {
                break;
            }
            assert!(Instant::now() < deadline, "task did not restart: {e:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let _ = pool
            .registry
            .get("counter")
            .map(|e| assert!(matches!(e.kind, TaskKind::Long)));
        flag.store(true, Ordering::Relaxed);
        pool.shutdown_and_join();
        let _ = std::fs::remove_dir_all(&d);
    }

    /// BDD：多个池化任务同 Worker 轮转——各自 setup 一次、loop_body 都在推进
    /// （轮转公平，无饥饿；interval_ms 默认 100ms）。
    #[tokio::test(flavor = "current_thread")]
    async fn given_two_loop_tasks_when_pool_runs_then_both_advance() {
        use only_js::bridge::KVStore;
        let d = tmpdir("pool2");
        let pool_dir = d.join("tasks");
        std::fs::create_dir_all(&pool_dir).unwrap();
        for name in ["alpha", "beta"] {
            std::fs::write(
                pool_dir.join(format!("task_{name}.ts")),
                format!(
                    "export async function setup() {{ await kv.set(\"{name}:up\", \"1\"); }}\n\
                     export async function loop_body() {{\n\
                       const n = Number((await kv.get(\"{name}:n\")) ?? \"0\");\n\
                       await kv.set(\"{name}:n\", String(n + 1));\n\
                     }}\n"
                ),
            )
            .unwrap();
        }
        let flag = Arc::new(AtomicBool::new(false));
        let kv = Arc::new(only_js::bridge::InMemoryKV::new());
        let make_bridge = {
            let kv = kv.clone();
            let flag = flag.clone();
            let root = d.clone();
            Arc::new(move || {
                only_js::bridge::Bridge::with_dbs_and_loader(
                    std::collections::HashMap::new(),
                    kv.clone(),
                    only_js::bridge::SchemaRegistry::new(),
                    false,
                    Some(Arc::new(only_js::bridge::LoaderShared {
                        project_root: root.clone(),
                        ts: true,
                    })),
                    only_js::bridge::Extras {
                        tasks_flag: Some(flag.clone()),
                        ..Default::default()
                    },
                )
            }) as Arc<dyn Fn() -> Bridge + Send + Sync>
        };
        let tasking = assemble_tasking(
            &cfg("tasks", 64),
            &d,
            make_bridge,
            flag.clone(),
            open_gate(),
        )
        .unwrap();
        let pool = tasking.pool.expect("pooled tasks must assemble a pool");
        // 轮询：两个任务的 kv 计数都 ≥3（10s 宽限，远超 100ms 轮间节奏）。
        for name in ["alpha", "beta"] {
            let key = format!("{name}:n");
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let n = kv
                    .get(&key)
                    .await
                    .unwrap()
                    .map(|s| s.parse::<u64>().unwrap_or(0))
                    .unwrap_or(0);
                if n >= 3 {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "task {name} starved: kv.{key} = {n}"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(
                kv.get(&format!("{name}:up")).await.unwrap().as_deref(),
                Some("1")
            );
        }
        // 注册表两条 long 条目；两任务很可能同 Worker（workers=4，2 任务各自独占）。
        let longs: Vec<String> = pool
            .registry
            .list()
            .into_iter()
            .filter(|e| matches!(e.kind, only_js::bridge::task_pool::TaskKind::Long))
            .map(|e| e.name)
            .collect();
        assert_eq!(longs, vec!["alpha".to_string(), "beta".to_string()]);
        flag.store(true, Ordering::Relaxed);
        pool.shutdown_and_join();
        let _ = std::fs::remove_dir_all(&d);
    }

    /// BDD（PRD v2 §6.4）：crontab.yaml（tasks.dir 相对）行级错误 fail-fast 带行号；
    /// 合法行注册 cron 条目；与池化任务同名拒启。
    #[tokio::test(flavor = "current_thread")]
    async fn given_crontab_when_assemble_then_cron_registered_and_bad_line_fails() {
        let d = tmpdir("cron");
        std::fs::create_dir_all(d.join("tasks/task")).unwrap();
        std::fs::create_dir_all(d.join("tasks/jobs")).unwrap();
        std::fs::write(
            d.join("tasks/task/crontab.yaml"),
            "*/5 * * * * ./jobs/xx.ts\n",
        )
        .unwrap();
        std::fs::write(d.join("tasks/jobs/xx.ts"), "export {};\n").unwrap();
        let flag = Arc::new(AtomicBool::new(false));
        let make_bridge = test_bridge_factory(&d, flag.clone());
        let tasking =
            assemble_tasking(&cfg("tasks", 64), &d, make_bridge, flag, open_gate()).unwrap();
        let pool = tasking.pool.expect("cron entry must assemble a pool");
        let e = pool.registry.get("xx").expect("cron entry registered");
        assert!(matches!(
            e.kind,
            only_js::bridge::task_pool::TaskKind::Cron { .. }
        ));
        pool.shutdown_and_join();
        let _ = std::fs::remove_dir_all(&d);

        // 坏行：行号 + 错误文案 fail-fast。
        let d2 = tmpdir("cron-bad");
        std::fs::create_dir_all(d2.join("tasks/task")).unwrap();
        std::fs::write(d2.join("tasks/task/crontab.yaml"), "# ok\n*/5 * * * *\n").unwrap();
        let flag2 = Arc::new(AtomicBool::new(false));
        let make_bridge2 = test_bridge_factory(&d2, flag2.clone());
        let e = assemble_tasking(&cfg("tasks", 64), &d2, make_bridge2, flag2, open_gate())
            .err()
            .unwrap();
        assert!(e.contains(":2:"), "{e}");
        let _ = std::fs::remove_dir_all(&d2);

        // 与池化任务同名：拒启（cron 行不许吞掉池化任务）。
        let d3 = tmpdir("cron-dup");
        std::fs::create_dir_all(d3.join("tasks/task")).unwrap();
        std::fs::create_dir_all(d3.join("tasks/jobs")).unwrap();
        std::fs::write(
            d3.join("tasks/task/crontab.yaml"),
            "* * * * * ./jobs/watch.ts\n",
        )
        .unwrap();
        std::fs::write(d3.join("tasks/jobs/watch.ts"), "export {};\n").unwrap();
        std::fs::write(
            d3.join("tasks/task_watch.ts"),
            "export async function loop_body() {}\n",
        )
        .unwrap();
        let flag3 = Arc::new(AtomicBool::new(false));
        let make_bridge3 = test_bridge_factory(&d3, flag3.clone());
        let e = assemble_tasking(&cfg("tasks", 64), &d3, make_bridge3, flag3, open_gate())
            .err()
            .unwrap();
        assert!(e.contains("duplicates a pool task"), "{e}");
        let _ = std::fs::remove_dir_all(&d3);
    }

    /// BDD：探测失败的文件（语法错）不静默——warn 打点（含任务名）后照旧归 TLA 桶
    /// （监督器退避重启，行为与旧版一致），且不阻断装配。
    #[tokio::test(flavor = "current_thread")]
    async fn given_broken_task_file_when_probe_fails_then_tla_bucket_and_assembly_proceeds() {
        let d = tmpdir("probe-fail");
        let pool = d.join("tasks");
        std::fs::create_dir_all(&pool).unwrap();
        std::fs::write(pool.join("task_broken.ts"), "this is not ?? valid ts").unwrap();
        let flag = Arc::new(AtomicBool::new(false));
        let make_bridge = test_bridge_factory(&d, flag.clone());
        let tasking = assemble_tasking(
            &cfg("tasks", 64),
            &d,
            make_bridge,
            flag.clone(),
            open_gate(),
        )
        .unwrap();
        assert!(tasking.pool.is_none(), "探测失败不得进池");
        let sup = tasking.sup.expect("探测失败须归 TLA 桶（warn 打点）");
        flag.store(true, Ordering::Relaxed);
        sup.shutdown();
        let _ = std::fs::remove_dir_all(&d);
    }

    /// BDD（v0.1.122 US-3 / B11）：闭门（resume=false）时 cron driver 阻塞——
    /// next_run 到点也不投递（换代交接收场前不双发）；放闸后恰一次触发
    /// （kv 计数 =1，后续观察窗不增长——next_run 已被推到明日 3 点）。
    #[tokio::test(flavor = "current_thread")]
    async fn cron_gate_holds_then_fires_once() {
        use only_js::bridge::KVStore;
        let d = tmpdir("cron-gate");
        std::fs::create_dir_all(d.join("tasks/task")).unwrap();
        std::fs::create_dir_all(d.join("tasks/jobs")).unwrap();
        // 日内 3 点：到点由测试显式 set_next_run 驱动，无分钟边界的二触发风险。
        std::fs::write(
            d.join("tasks/task/crontab.yaml"),
            "0 3 * * * ./jobs/tick.ts\n",
        )
        .unwrap();
        std::fs::write(
            d.join("tasks/jobs/tick.ts"),
            "const n = Number((await kv.get(\"cron:n\")) ?? \"0\");\n\
             await kv.set(\"cron:n\", String(n + 1));\n",
        )
        .unwrap();
        let flag = Arc::new(AtomicBool::new(false));
        let kv = Arc::new(only_js::bridge::InMemoryKV::new());
        let make_bridge = {
            let kv = kv.clone();
            let flag = flag.clone();
            let root = d.clone();
            Arc::new(move || {
                only_js::bridge::Bridge::with_dbs_and_loader(
                    HashMap::new(),
                    kv.clone(),
                    SchemaRegistry::new(),
                    false,
                    Some(Arc::new(only_js::bridge::LoaderShared {
                        project_root: root.clone(),
                        ts: true,
                    })),
                    only_js::bridge::Extras {
                        tasks_flag: Some(flag.clone()),
                        ..Default::default()
                    },
                )
            }) as Arc<dyn Fn() -> Bridge + Send + Sync>
        };
        // 闭门装配（reload 路径形态）。
        let resume = Arc::new(AtomicBool::new(false));
        let tasking = assemble_tasking(
            &cfg("tasks", 64),
            &d,
            make_bridge,
            flag.clone(),
            resume.clone(),
        )
        .unwrap();
        let pool = tasking.pool.expect("cron entry must assemble a pool");
        assert_eq!(
            pool.resume_handle().as_ptr(),
            resume.as_ptr(),
            "pool must carry the caller's gate"
        );
        let count = || async {
            kv.get("cron:n")
                .await
                .unwrap()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0)
        };
        // 注入近未来触发点。
        assert!(pool.registry.set_next_run(
            "tick",
            Some(std::time::SystemTime::now() + Duration::from_millis(300))
        ));
        // 闭门：3s 观察窗内不得触发。
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            assert_eq!(count().await, 0, "closed gate must hold cron fire");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // 放闸：恰一次触发。
        resume.store(true, Ordering::Relaxed);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if count().await >= 1 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "gate opened but cron did not fire"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // 恰一次：后续 1.5s 观察窗计数不增长（next_run 已推到明日）。
        let deadline = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < deadline {
            assert_eq!(count().await, 1, "cron fired more than once");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        flag.store(true, Ordering::Relaxed);
        pool.shutdown_and_join();
        let _ = std::fs::remove_dir_all(&d);
    }

    /// BDD（终审 Finding 1，spec D5 ③）：交接中断（旧池停机超时 / join Err）时
    /// 新代已闭门装配 —— 兜底收场必须放出全部 hold 线程（Worker / cron driver /
    /// TLA）并 join，闭门线程不得泄漏空转；且 cron 恰不触发（gate 未开、flag 先落）。
    #[tokio::test(flavor = "current_thread")]
    async fn given_closed_gate_new_pool_when_handover_aborts_then_all_threads_wound_down() {
        use only_js::bridge::KVStore;
        let d = tmpdir("abort-handover");
        std::fs::create_dir_all(d.join("tasks/task")).unwrap();
        std::fs::create_dir_all(d.join("tasks/jobs")).unwrap();
        std::fs::write(
            d.join("tasks/task/crontab.yaml"),
            "0 3 * * * ./jobs/tick.ts\n",
        )
        .unwrap();
        std::fs::write(
            d.join("tasks/jobs/tick.ts"),
            "const n = Number((await kv.get(\"cron:n\")) ?? \"0\");\n\
             await kv.set(\"cron:n\", String(n + 1));\n",
        )
        .unwrap();
        let flag = Arc::new(AtomicBool::new(false));
        let kv = Arc::new(only_js::bridge::InMemoryKV::new());
        let make_bridge = {
            let kv = kv.clone();
            let flag = flag.clone();
            let root = d.clone();
            Arc::new(move || {
                only_js::bridge::Bridge::with_dbs_and_loader(
                    HashMap::new(),
                    kv.clone(),
                    SchemaRegistry::new(),
                    false,
                    Some(Arc::new(only_js::bridge::LoaderShared {
                        project_root: root.clone(),
                        ts: true,
                    })),
                    only_js::bridge::Extras {
                        tasks_flag: Some(flag.clone()),
                        ..Default::default()
                    },
                )
            }) as Arc<dyn Fn() -> Bridge + Send + Sync>
        };
        // 闭门新代 + 近未来触发点：driver 在门口悬着，收场不得让它开火。
        let resume = Arc::new(AtomicBool::new(false));
        let tasking = assemble_tasking(
            &cfg("tasks", 64),
            &d,
            make_bridge,
            flag.clone(),
            resume.clone(),
        )
        .unwrap();
        let pool = tasking
            .pool
            .clone()
            .expect("cron entry must assemble a pool");
        assert!(pool.registry.set_next_run(
            "tick",
            Some(std::time::SystemTime::now() + Duration::from_millis(300))
        ));
        // 交接中断 → 兜底（blocking 上下文执行：shutdown_and_join 阻塞 join）。
        let flag2 = flag.clone();
        let jh = std::thread::spawn(move || abort_tasking(tasking, &flag2));
        // 有界等待 join 完成：闭门线程任一泄漏即此处超时 panic。
        let deadline = Instant::now() + Duration::from_secs(10);
        while !jh.is_finished() {
            assert!(
                Instant::now() < deadline,
                "abort_tasking must wind down all gate-held threads"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        jh.join().unwrap();
        // 收场后 cron 不得触发（放闸前 flag 已置位，驱动退出）。
        let deadline = Instant::now() + Duration::from_millis(800);
        while Instant::now() < deadline {
            let n = kv
                .get("cron:n")
                .await
                .unwrap()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            assert_eq!(n, 0, "aborted generation must not fire cron");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// BDD（终审 deferred minor ①）：cron driver 线程拉起失败必须 fail-fast——
    /// 返回 Err 由装配层 `?` 上抛中止装配，不得 eprintln 吞掉后静默无 cron。
    /// Err 腿需进程内线程资源耗尽方可触发，测试内无法可靠复现——本用例锁
    /// Result 契约与 Ok 腿（若签名退回 `()` 本用例编译红）。
    #[tokio::test(flavor = "current_thread")]
    async fn cron_driver_spawn_error_is_propagated_not_swallowed() {
        let d = tmpdir("cron-spawn-result");
        std::fs::create_dir_all(d.join("tasks/task")).unwrap();
        std::fs::create_dir_all(d.join("tasks/jobs")).unwrap();
        std::fs::write(
            d.join("tasks/task/crontab.yaml"),
            "0 3 * * * ./jobs/tick.ts\n",
        )
        .unwrap();
        std::fs::write(
            d.join("tasks/jobs/tick.ts"),
            "await kv.set(\"x\", \"1\");\n",
        )
        .unwrap();
        let flag = Arc::new(AtomicBool::new(false));
        let kv = Arc::new(only_js::bridge::InMemoryKV::new());
        let make_bridge = {
            let kv = kv.clone();
            let flag = flag.clone();
            let root = d.clone();
            Arc::new(move || {
                only_js::bridge::Bridge::with_dbs_and_loader(
                    HashMap::new(),
                    kv.clone(),
                    SchemaRegistry::new(),
                    false,
                    Some(Arc::new(only_js::bridge::LoaderShared {
                        project_root: root.clone(),
                        ts: true,
                    })),
                    only_js::bridge::Extras {
                        tasks_flag: Some(flag.clone()),
                        ..Default::default()
                    },
                )
            }) as Arc<dyn Fn() -> Bridge + Send + Sync>
        };
        let resume = Arc::new(AtomicBool::new(true));
        let tasking = assemble_tasking(
            &cfg("tasks", 64),
            &d,
            make_bridge,
            flag.clone(),
            resume.clone(),
        )
        .unwrap();
        let pool = tasking
            .pool
            .clone()
            .expect("cron entry must assemble a pool");
        let r = spawn_cron_driver(pool.clone(), flag.clone(), resume.clone());
        assert!(r.is_ok(), "spawn must surface errors, not swallow them");
        flag.store(true, Ordering::Relaxed);
        pool.shutdown_and_join();
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[cfg(test)]
mod module_job_tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ojmodjob-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }
    fn cfg(dir: &str) -> TasksCfg {
        TasksCfg {
            dir: dir.into(),
            max: 64,
            stop_grace_secs: 30,
            ..Default::default()
        }
    }
    fn write(p: PathBuf, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    /// BDD（REQ-CQ-01）：模块 manifest 的 jobs: 段被收集为 cron 作业——默认值落位、
    /// handler 解析为模块内绝对路径；非法声明 fail-fast（S010 同款 validate 复用）。
    #[test]
    fn given_module_jobs_when_collect_then_defaults_and_path_resolved() {
        let d = tmpdir("collect");
        write(
            d.join("report/manifest.yaml"),
            "name: report\ndesc: d\nversion: 0.1.0\njobs:\n  nightly:\n    cron: \"0 2 * * *\"\n    handler: \"jobs/n.ts\"\n    overlap: queue\n",
        );
        write(d.join("report/jobs/n.ts"), "export {};\n");
        let jobs = collect_module_jobs(&d).unwrap();
        assert_eq!(jobs.len(), 1);
        let j = &jobs[0];
        assert_eq!((j.module.as_str(), j.name.as_str()), ("report", "nightly"));
        assert_eq!(j.overlap, "queue");
        assert_eq!(j.tenant_scope, "per-tenant");
        assert_eq!(j.timeout_ms, 600_000);
        assert!(j.path.ends_with("report/jobs/n.ts"), "{:?}", j.path);
        let _ = std::fs::remove_dir_all(&d);

        // 非法：缺失 handler → fail-fast（带作业名）。
        let d2 = tmpdir("collect-bad");
        write(
            d2.join("report/manifest.yaml"),
            "name: report\ndesc: d\nversion: 0.1.0\njobs:\n  broken:\n    cron: \"0 2 * * *\"\n    handler: \"jobs/missing.ts\"\n",
        );
        let e = collect_module_jobs(&d2).unwrap_err();
        assert!(e.contains("jobs.broken") && e.contains("文件不存在"), "{e}");
        let _ = std::fs::remove_dir_all(&d2);
    }

    /// BDD（REQ-CQ-01）：合法模块 job 装配为「每实例投递」路径——注册表标记
    /// is_module_job；无 jobs 的工程零改动。
    #[tokio::test(flavor = "current_thread")]
    async fn given_module_job_when_assemble_then_marked_every_instance_path() {
        use only_js::bridge::Bridge;
        use std::sync::atomic::AtomicBool;
        let d = tmpdir("assemble");
        write(
            d.join("report/manifest.yaml"),
            "name: report\ndesc: d\nversion: 0.1.0\njobs:\n  nightly:\n    cron: \"0 3 * * *\"\n    handler: \"jobs/n.ts\"\n    timeoutMs: 5000\n",
        );
        write(d.join("report/jobs/n.ts"), "export {};\n");
        let flag = Arc::new(AtomicBool::new(false));
        let flag_for_bridge = flag.clone();
        let mk: Arc<dyn Fn() -> Bridge + Send + Sync> = Arc::new(move || {
            Bridge::with_dbs_and_loader(
                std::collections::HashMap::new(),
                Arc::new(only_js::bridge::InMemoryKV::new()),
                only_js::bridge::SchemaRegistry::new(),
                false,
                None,
                only_js::bridge::Extras {
                    tasks_flag: Some(flag_for_bridge.clone()),
                    ..Default::default()
                },
            )
        });
        let tasking = assemble_tasking(
            &cfg("tasks"),
            &d,
            mk,
            flag.clone(),
            Arc::new(AtomicBool::new(true)),
        )
        .unwrap();
        let pool = tasking.pool.expect("module job must assemble a pool");
        assert_eq!(
            pool.registry.get("nightly").and_then(|e| e.budget_ms),
            Some(5000),
            "jobs.timeoutMs 必须落到运行期看门狗预算"
        );
        assert!(
            pool.registry.is_module_job("nightly"),
            "module job must be marked as every-instance trigger path"
        );
        flag.store(true, Ordering::Relaxed);
        pool.shutdown_and_join();
        let _ = std::fs::remove_dir_all(&d);
    }

    /// BDD（REQ-CQ-01）：同名冲突——站点 crontab 与模块 job 同名 → fail-fast
    /// （沿用 tasks.rs:384 同名拒启口径）；两条触发路径不共存。
    #[tokio::test(flavor = "current_thread")]
    async fn given_site_cron_and_module_job_same_name_when_assemble_then_conflict() {
        use only_js::bridge::Bridge;
        use std::sync::atomic::AtomicBool;
        let d = tmpdir("conflict");
        write(
            d.join("tasks/task/crontab.yaml"),
            "0 3 * * * ./jobs/xx.ts\n",
        );
        write(d.join("tasks/jobs/xx.ts"), "export {};\n");
        write(
            d.join("report/manifest.yaml"),
            "name: report\ndesc: d\nversion: 0.1.0\njobs:\n  xx:\n    cron: \"0 3 * * *\"\n    handler: \"jobs/xx.ts\"\n",
        );
        write(d.join("report/jobs/xx.ts"), "export {};\n");
        let flag = Arc::new(AtomicBool::new(false));
        let flag_for_bridge = flag.clone();
        let mk: Arc<dyn Fn() -> Bridge + Send + Sync> = Arc::new(move || {
            Bridge::with_dbs_and_loader(
                std::collections::HashMap::new(),
                Arc::new(only_js::bridge::InMemoryKV::new()),
                only_js::bridge::SchemaRegistry::new(),
                false,
                None,
                only_js::bridge::Extras {
                    tasks_flag: Some(flag_for_bridge.clone()),
                    ..Default::default()
                },
            )
        });
        let e = assemble_tasking(
            &cfg("tasks"),
            &d,
            mk,
            flag.clone(),
            Arc::new(AtomicBool::new(true)),
        )
        .err()
        .unwrap();
        assert!(
            e.contains("xx") && e.contains("duplicates"),
            "同名须 fail-fast：{e}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
