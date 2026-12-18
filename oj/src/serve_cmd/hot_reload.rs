//! 热更服务分支（v0.2.3 自 mod.rs 拆出）：`serve_hot_reload_branch` 起 swappable
//! 服务、`do_reload` 影子装配换代、配置 diff 三清单（diff_configs）与 mount 锁 diff。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use only_js::bridge::ModuleIndex;
use only_js::config::Config;

use super::{
    MAIL_DRAIN_TIMEOUT, admission_gate, daemon_ready, fold_cli_mounts, load_cfg, shutdown_signal,
};
use crate::app::{App, ResourceProfiles};
use crate::args::ServeArgs;
use crate::tasks::Tasking;

/// 热更新服务形态（v1，`server.reload_api=true`）：构造 `ReloadState` + 注入
/// `reload_executor` 闭包，经 `App::serve_hot_reload` 起 swappable 服务。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn serve_hot_reload_branch(
    app: &App,
    addr: SocketAddr,
    args: &ServeArgs,
    top: &serde_json::Value,
    config_dir: &Path,
    base: &str,
    dir: &Path,
    profiles: &ResourceProfiles,
    task_flag: Arc<std::sync::atomic::AtomicBool>,
    initial_tasking: Tasking,
    static_only: bool,
    ts: bool,
    prefixes: Vec<String>,
    config_path: PathBuf,
    // 热更触发槽（ojm PR-3）：run() 创建并已随首代 App::from_config 冻结进
    // Extras/StableState；本函数在 ReloadState + set_executor 之后 set 内容。
    reload_slot: Arc<std::sync::OnceLock<only_js::bridge::reload_bridge::ReloadExecutorLike>>,
    // 模块索引（`--module-root`）：跨代同一 Arc（布局由命令行给定，热更不重新发现）。
    module_index: Option<Arc<ModuleIndex>>,
) -> Result<(), String> {
    // 首代归一 raw 文档作为幂等/diff 基线（reload 路径一致，稳定）。
    // 用 raw 文档而非解析后的 `Config`：避免对核心 `Config` 强加 `Serialize` /
    // `Clone`（涉及大量子段类型），且 CLI/进程级覆盖在进程生命周期内不变，
    // 落盘文件内容即热更真触发源，足以做幂等判定与段 diff。
    let baseline_raw =
        std::fs::read(&config_path).map_err(|e| format!("reload baseline read: {e}"))?;
    let baseline_doc: serde_yaml::Value =
        serde_yaml::from_slice(&baseline_raw).map_err(|e| format!("reload baseline parse: {e}"))?;
    let baseline_sha = doc_sha(&baseline_doc).map_err(|e| format!("reload baseline sha: {e}"))?;
    // 首代 manifests 锁快照（v0.1.122 D1）：与 do_reload 同源的 cfg 归一后解锁。
    let (mut cfg0, _, _) = load_cfg(args.config.as_deref(), true)?;
    fold_cli_mounts(&mut cfg0, args)?;
    let baseline_locks = release_locks(&cfg0, config_dir)?;
    let baseline_modules = lock_union_names(&baseline_locks);
    let ctx = Arc::new(HotReloadCtx {
        args: args.clone(),
        top: top.clone(),
        config_dir: config_dir.to_path_buf(),
        base: base.to_string(),
        dir: dir.to_path_buf(),
        profiles: profiles.clone(),
        backend: app.backend(),
        current_doc: tokio::sync::Mutex::new(baseline_doc),
        current_sha: tokio::sync::Mutex::new(baseline_sha),
        current_locks: tokio::sync::Mutex::new(baseline_locks),
        config_path: config_path.clone(),
        module_index: module_index.clone(),
        tasking: tokio::sync::Mutex::new(initial_tasking),
        current_task_flag: Arc::new(tokio::sync::Mutex::new(task_flag)),
        committer: tokio::sync::OnceCell::new(),
        // 热更触发槽（ojm PR-3）：do_reload 每代重建 App 时随 from_config 穿参，
        // 保证槽指针跨代同一（槽内容本代已填，重建桥后 reloadConfig 依旧有效）。
        reload_slot: reload_slot.clone(),
    });

    let rs = serve::reload::ReloadState::new(
        Arc::new(app.router()),
        prefixes,
        app.auth_guard(),
        true,
        config_path,
        None,
        baseline_modules,
    );
    let committer = rs.committer();
    ctx.set_committer(committer);
    rs.set_executor(build_reload_executor(ctx.clone())).await;
    // 槽位后填（ojm PR-3）：闭包走 ReloadState 共享处理体（trigger_sync）——
    // 与 HTTP POST 同一 executor 实例、同一把 reload_lock。OnceLock set 失败 =
    // 二次装配；本进程 ReloadState 只构造一次，理论不可达，保留首填（同一 rs，
    // 语义等价）仅记 warn。
    let rs_for_slot = rs.clone();
    let slot_exec: only_js::bridge::reload_bridge::ReloadExecutorLike =
        Arc::new(move |force: bool| rs_for_slot.trigger_sync(force));
    if reload_slot.set(slot_exec).is_err() {
        eprintln!("warn: reload slot already set; keeping the first executor");
    }

    let (bound, h) = app
        .serve_hot_reload(addr, rs, shutdown_signal(ctx.current_task_flag.clone()))
        .await?;
    // daemon 子进程：监听已绑定 = 启动成功落定，回传父进程（非 daemon 子进程 no-op）。
    daemon_ready::ok();
    println!(
        "oj serve listening on http://{bound}{} (dir={}, {}, hot-reload on)",
        base,
        dir.display(),
        if static_only {
            "static-only"
        } else if ts {
            "dev/ts"
        } else {
            "release/js"
        }
    );
    h.await.map_err(|e| format!("server task: {e}"))?;
    // 停机：关闭最新一代任务池（可能在重载中已切换）。
    let mut latest = ctx.tasking.lock().await;
    let pool2 = latest.pool.clone();
    // `TaskSupervisor` 无 `Default` 故不能用 `Option::take()`，这里显式 replace。
    #[allow(clippy::mem_replace_option_with_none)]
    let sup2 = std::mem::replace(&mut latest.sup, None);
    drop(latest);
    tokio::task::spawn_blocking(move || {
        if let Some(sup) = sup2 {
            sup.shutdown();
        }
        if let Some(p) = pool2 {
            p.shutdown_and_join();
        }
    })
    .await
    .map_err(|e| format!("tasks shutdown: {e}"))?;
    app.drain_mail(MAIL_DRAIN_TIMEOUT).await;
    Ok(())
}

/// 热更共享上下文（executor 闭包捕获）。
pub(crate) struct HotReloadCtx {
    pub(crate) args: ServeArgs,
    pub(crate) top: serde_json::Value,
    pub(crate) config_dir: PathBuf,
    pub(crate) base: String,
    pub(crate) dir: PathBuf,
    pub(crate) profiles: ResourceProfiles,
    /// 复用后端（含全部连接池 + 插件 vtable），热更不重建（§5 ②）。
    pub(crate) backend: Arc<crate::app::Backend>,
    /// 当前代归一 raw 文档（段 diff 基线）+ 其 sha256（幂等判定）。
    pub(crate) current_doc: tokio::sync::Mutex<serde_yaml::Value>,
    pub(crate) current_sha: tokio::sync::Mutex<String>,
    /// 当前代 manifests 锁逐文件快照（v0.1.122 D1）：键 = 锁文件绝对路径。
    /// 变化检测的另一半——config 未动但锁变（装/卸模块）也触发重装配。
    pub(crate) current_locks: tokio::sync::Mutex<LockSnapshot>,
    /// 配置路径（幂等读取落盘文件用）。
    pub(crate) config_path: PathBuf,
    /// 当前代任务池（重载交接）。
    pub(crate) tasking: tokio::sync::Mutex<Tasking>,
    /// 当前代任务池停机 flag 的「运行时指向」：热更后 `do_reload` 会把它换成
    /// 新一代池的 flag，SIGTERM 经 `shutdown_signal` 精确停机在跑的那一代池。
    pub(crate) current_task_flag: Arc<tokio::sync::Mutex<Arc<std::sync::atomic::AtomicBool>>>,
    /// 提交句柄（构造 ReloadState 后注入，避免循环依赖）。
    pub(crate) committer: tokio::sync::OnceCell<serve::reload::Committer>,
    /// 热更触发槽（ojm PR-3）：与首代 Extras/StableState.reload 同一 Arc；
    /// do_reload 每代重建 App 时随 from_config 穿参，槽指针跨代同一。
    pub(crate) reload_slot:
        Arc<std::sync::OnceLock<only_js::bridge::reload_bridge::ReloadExecutorLike>>,
    /// 模块索引（`--module-root`）：跨代同一 Arc——模块布局由命令行给定，热更只换
    /// 配置与路由，不重新发现模块（新增模块目录需重启，见文档）。
    pub(crate) module_index: Option<Arc<ModuleIndex>>,
}

impl HotReloadCtx {
    pub(crate) fn set_committer(&self, c: serve::reload::Committer) {
        let _ = self.committer.set(c);
    }

    async fn committer(&self) -> &serve::reload::Committer {
        self.committer.get().expect("committer set before reload")
    }
}

/// 构造 `reload_executor` 闭包：在独立线程 + 多线 runtime 跑 `do_reload`
/// （`from_config` 含 DB verify / 模块转译 / 任务池交接，需在带 blocking 池的多线
/// runtime 上跑，current_thread 会因内部 spawn/join 段死锁；禁止在 axum handler
/// 直接 await，故包一层独立线程）。
pub(crate) fn build_reload_executor(ctx: Arc<HotReloadCtx>) -> serve::reload::ReloadExecutor {
    Arc::new(move |force: bool| {
        let ctx = ctx.clone();
        let handle = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(4)
                .enable_all()
                .build()
                .map_err(|e| (500u16, format!("reload runtime: {e}")))?;
            rt.block_on(async { do_reload(&ctx, force).await })
        });
        handle
            .join()
            .unwrap_or_else(|_| Err((500u16, "reload thread panicked".to_string())))
    })
}

/// manifests 锁逐文件快照：键 = 锁文件绝对路径，值 = 名→版本（`load_lock` 产物）。
pub(crate) type LockSnapshot = HashMap<PathBuf, std::collections::BTreeMap<String, String>>;

/// 把 manifests 锁 diff 并入三清单（applied 追加 `±name@ver`，同名先减后增），
/// 返回锁是否变化。supervisor `apply_patch` 与单进程 `do_reload` 共用（DRY）。
pub(crate) fn apply_lock_diff(
    diff: &mut (Vec<String>, Vec<String>, Vec<String>),
    old: &LockSnapshot,
    new: &LockSnapshot,
) -> bool {
    let changed = locks_changed(old, new);
    if changed {
        let merged_old: std::collections::BTreeMap<String, String> =
            old.values().flat_map(|m| m.clone()).collect();
        let merged_new: std::collections::BTreeMap<String, String> =
            new.values().flat_map(|m| m.clone()).collect();
        diff.0.extend(lock_diff(&merged_old, &merged_new));
    }
    changed
}

/// 单次热更全流程（§5）：归一 → 影子装配（复用后端）→ 任务池交接 → swap + 三清单。
/// `force=true`（v0.1.123）：跳过 unchanged 幂等闸门强制影子装配换代（applied
/// 可空、`unchanged` 恒 false）——`?force=1` / `reloadConfig(force)` 同源；
/// force 不改变闸门基线（commit 后 current_* 照常更新）。
async fn do_reload(
    ctx: &HotReloadCtx,
    force: bool,
) -> Result<serve::reload::ReloadOutcome, (u16, String)> {
    // ① 归一：load_cfg（解密→类型→mounts→legacy 键）→ fold_cli_mounts 重放 →
    //    cert/key 覆盖重放 → admission_gate。
    let (mut cfg, _, _) = load_cfg(ctx.args.config.as_deref(), true).map_err(|e| (400u16, e))?;
    fold_cli_mounts(&mut cfg, &ctx.args).map_err(|e| (400u16, e))?;
    if let Some(p) = ctx.args.cert_path.clone() {
        cfg.server.certificate_path = p;
    }
    if let Some(p) = ctx.args.key_path.clone() {
        cfg.server.public_key_path = p;
    }
    admission_gate(&cfg).map_err(|e| (400u16, e))?;
    // 幂等 / diff 基线：归一 raw 文档（落盘文件解析，CLI 覆盖在进程生命周期不变）。
    let raw = std::fs::read(&ctx.config_path).map_err(|e| (400u16, format!("read config: {e}")))?;
    let doc: serde_yaml::Value =
        serde_yaml::from_slice(&raw).map_err(|e| (400u16, format!("parse config: {e}")))?;
    let sha = doc_sha(&doc).map_err(|e| (400u16, e))?;
    // 幂等（v0.1.122 D1）：config sha 与 manifests 锁**双双未变**才 unchanged
    // （不装配、不 swap）。只看 sha 会漏「config 未动、锁变」的装/卸（卸载空转）。
    // force=true 跳过本闸门（v0.1.123）。
    let cur_gen = ctx.committer().await.generation().await;
    let sha_same = {
        let cur = ctx.current_sha.lock().await;
        *cur == sha
    };
    let new_locks =
        release_locks(&cfg, &ctx.config_dir).map_err(|e| (400u16, format!("manifests: {e}")))?;
    let locks_same = {
        let cur = ctx.current_locks.lock().await;
        !locks_changed(&cur, &new_locks)
    };
    if !force && sha_same && locks_same {
        return Ok(serve::reload::ReloadOutcome {
            generation: cur_gen,
            applied: vec![],
            restart_pending: vec![],
            kept_listener: vec![],
            unchanged: true,
        });
    }
    // 段 diff 三清单（旧代 vs 新代）。
    let old_doc = ctx.current_doc.lock().await.clone();
    let mut diff = diff_configs(&old_doc, &doc);
    // manifests 锁 diff（merged 口径，跨挂载移动 = 无差）→ applied 追加 +/-name@ver（D2）。
    let cur_locks = ctx.current_locks.lock().await;
    apply_lock_diff(&mut diff, &cur_locks, &new_locks);
    drop(cur_locks); // commit 段还要 lock().await 写回——tokio Mutex 不可重入
    let (applied, restart_pending, kept_listener) = diff;
    // ② 影子装配（复用旧 Backend：不重建连接池、不二次 init 插件；迁移强制 verify-only）。
    // `cfg` 整体移入 `from_config`；任务配置先取出克隆供下方任务池交接。
    let tasks_cfg = cfg.tasks.clone();
    let mut new_app = App::from_config(
        cfg,
        &ctx.top,
        &ctx.config_dir,
        false,
        &ctx.profiles,
        Some(ctx.backend.clone()),
        // 槽指针随代传递（ojm PR-3）：复用 Backend 时 Extras 不重建，但同一 Arc
        // 的传入保证「每代热更新建 App 同样带槽」，热更一次后 reloadConfig 不失效。
        Some(ctx.reload_slot.clone()),
        ctx.module_index.clone(),
    )
    .await
    .map_err(|e| (400u16, e))?;
    // ③ 任务池交接（顺序：先建新池 fail-fast，再停旧池——回滚完整：新池失败则旧池仍跑）。
    // 换代闸（v0.1.122 US-3 ②）：新池闭门装配——cron driver / Worker / TLA 任务
    // hold 在门口，旧代收场后统一放闸，消灭「新旧两池同时在跑」的双发窗口。
    let new_flag = new_app.tasks_flag();
    let new_tasking = {
        // 旧池用「上一代」flag 停机：取出 current_task_flag 当前指向的旧 flag，
        // 置位使其退出；随后把 current_task_flag 指向新 flag，使 SIGTERM 精确停机
        // 当前在跑的新池（spec §6 ⑤）。
        let old_flag = ctx.current_task_flag.lock().await.clone();
        let mut old = ctx.tasking.lock().await;
        let resume = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let t = crate::tasks::assemble_tasking(
            &tasks_cfg,
            &ctx.dir,
            new_app.make_task_bridge(),
            new_flag.clone(),
            resume.clone(),
        )
        .map_err(|e| (500u16, e))?;
        // 旧池停机（flag 置位 → 驱动退出；spawn_blocking 同步 join，10s 有界——
        // 超时 500 拒绝本次 reload，避免无限挂死在拒不退出的旧任务上）。
        old_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        let old_pool = old.pool.clone();
        // `TaskSupervisor` 无 `Default` 故不能用 `Option::take()`，这里显式 replace。
        #[allow(clippy::mem_replace_option_with_none)]
        let old_sup = std::mem::replace(&mut old.sup, None);
        drop(old);
        let stop_old = tokio::task::spawn_blocking(move || {
            if let Some(p) = old_pool {
                p.shutdown_and_join();
            }
            if let Some(s) = old_sup {
                s.shutdown();
            }
        });
        let outcome = match tokio::time::timeout(std::time::Duration::from_secs(10), stop_old).await
        {
            Ok(r) => r.map_err(|e| (500u16, format!("join old task pool: {e}"))),
            Err(_) => Err((
                500u16,
                "old task pool did not stop within 10s — reload aborted".to_string(),
            )),
        };
        if let Err(e) = outcome {
            // 交接中断（旧池 10s 未停 / join Err）：新代已闭门装配 → 就地收场
            // （置位换代 flag 放出 hold 线程 + 停池 join），防闭门线程泄漏空转
            // （spec D5 ③ / 终审 Finding 1）；本次 reload 照常拒绝。
            let flag = new_flag.clone();
            let _ =
                tokio::task::spawn_blocking(move || crate::tasks::abort_tasking(t, &flag)).await;
            return Err(e);
        }
        // worker plane 换代清扫（v0.1.150 P1a T5，评审 R1 上移）：旧池 join 成功之后、
        // **放闸之前**——放闸即释放新代任务线程，sweep 留在放闸后会让窗口内的新代
        // spawn 以旧代数入册（先入册 = 出生即被当旧代误杀；后入册 = 带过期代数漏扫
        // 到下次 reload）。放闸前换完代，放闸后一切 spawn 必记新代；对 brief 字面
        // 「旧任务池 join 之后、App swap 之前」的满足不变。空闲旧代 worker 即时
        // terminate；忙者消息边界 retire（dispatch 回到循环顶自葬——P0 语义）。
        // manager 跨代同一（热更复用 Backend，StableState.work 烘焙链共享同一 Arc）。
        if let Some(mgr) = ctx.backend.stable().work.as_ref() {
            mgr.bump_generation();
            mgr.sweep_generation(mgr.generation());
        }
        // 旧代收场 → 放闸：新代 cron / Worker / TLA 任务开工（恰在此刻，无双发窗口）。
        resume.store(true, std::sync::atomic::Ordering::SeqCst);
        t
    };
    // 任务管理 API 随新代重建（有池才挂）。
    if let Some(p) = new_tasking.pool.clone() {
        let state = new_app.tasks_api_state(p.registry.clone(), Some(p));
        new_app.merge_router(serve::tasks::tasks_router(&ctx.base, state));
    }
    // ④ watch swap：新 Router 送入通道，旧 App 随在途请求完成自然 drain。
    let new_inner = std::sync::Arc::new(new_app.router());
    let generation = ctx
        .committer()
        .await
        .commit(new_inner, sha.clone(), lock_union_names(&new_locks))
        .await;
    // —— commit 返回后无 await 间隔（v0.1.122 D3）：换代 + 清单落盘同一同步段。
    //    此前的任何 Err（cfg 归一 / 影子装配 / 抢注 / 任务交接）都已提前返回，
    //    失败路径零指针移动。残余窗口（commit 后、swap 前落在新路由的请求）
    //    读旧代装配 fail-closed：白名单外 SQL 被拒，无特权泄漏。
    if let Some(next) = new_app.take_pending_assembly() {
        ctx.backend.swap_assembly(next);
    }
    *ctx.current_doc.lock().await = doc;
    *ctx.current_sha.lock().await = sha;
    *ctx.current_locks.lock().await = new_locks;
    *ctx.tasking.lock().await = new_tasking;
    // 当前代 flag 指向新池：后续 SIGTERM 精确停机这一代（spec §6 ⑤）。
    *ctx.current_task_flag.lock().await = new_flag.clone();
    Ok(serve::reload::ReloadOutcome {
        generation,
        applied,
        restart_pending,
        kept_listener,
        unchanged: false,
    })
}

/// 归一 raw 文档的 sha256（幂等 / 代际追踪用）。raw 文档 → 规范 JSON → sha256。
pub(crate) fn doc_sha(doc: &serde_yaml::Value) -> Result<String, String> {
    let v = serde_json::to_value(doc).map_err(|e| format!("cfg doc: {e}"))?;
    let s = serde_json::to_string(&v).map_err(|e| format!("cfg enc: {e}"))?;
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    h.update(s.as_bytes());
    Ok(format!("{:x}", h.finalize()))
}

/// 新旧归一 raw 文档顶层段逐段 diff → 三清单（§6 矩阵）。
/// 比对 `known_top_level_keys` 范围内各段（serde_yaml::Value 的 PartialEq）。
pub(crate) fn diff_configs(
    old: &serde_yaml::Value,
    new: &serde_yaml::Value,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut applied = Vec::new();
    let mut restart_pending = Vec::new();
    let mut kept_listener = Vec::new();
    for key in only_js::config::known_top_level_keys() {
        let o = old.get(key);
        let n = new.get(key);
        if o == n {
            continue;
        }
        match *key {
            "db" | "redis" | "blob" | "es" | "broker" | "smtp" | "ldap" | "kafkas" | "rabbits"
            | "plugins" | "plugins_dir" | "secrets" => restart_pending.push((*key).to_string()),
            "auth" => {
                // v0.1.146（上游提案 no-restart-after-market-install 方案 A）：键粒度——
                // `auth.anonymous_paths` 自 v0.1.122 D4 起随换代即时生效（宿主前置
                // 管线随影子装配 per-App 重建，reload.swap 后即刻放行）；其余键
                // （jwt_secret / signing_method / token 时长 / cookie）走 oj-auth
                // 插件 init 期冻结 cfg（reload 复用 Backend 不重 init）——仅这些
                // 非anon 键变化才报 restart_pending，仅 anon 变化归 applied。
                // 市场首装只接线 anonymous_paths → 不再产生无谓的「重启要求」。
                let strip_anon = |v: Option<&serde_yaml::Value>| -> Option<serde_yaml::Value> {
                    // 剥 anon 后剩空 mapping = 其余键全缺省 == 段缺席（缺席也是全缺省）。
                    v.and_then(|a| {
                        let mut m = a.clone();
                        if let Some(map) = m.as_mapping_mut() {
                            map.remove(serde_yaml::Value::from("anonymous_paths"));
                        }
                        match m.as_mapping() {
                            Some(map) if map.is_empty() => None,
                            _ => Some(m),
                        }
                    })
                };
                if strip_anon(o) == strip_anon(n) {
                    applied.push((*key).to_string());
                } else {
                    restart_pending.push((*key).to_string());
                }
            }
            // 特权面段（ojm PR-3 安全阻塞项 3 修复，显式验收项）：platform.modules
            // （reloadConfig 等平台 API 资格）与 fs（jail 授权面）若随热更生效 =
            // 特权模块可热改自己的白名单（自提权链）。归 restart_pending：验证合法
            // 但必须重启生效，HTTP 与 JS 回调两侧一致。
            "platform" | "fs" => restart_pending.push((*key).to_string()),
            // U-1 v0.1.93：访问控制策略段（`db_access:` / `db_client:`）改动**不强行热生效**
            // —— StableState 不可变，强行热改会破坏红线。纳入已知键并标 restart_pending，
            // 让运维明确知道「改了这两段必须重启」，消除旧授权静默盲区的误标 `applied`。
            // work / chrome：WorkerManager 与 ChromeManager 均为进程级单例，热更沿用旧实例。
            "db_access" | "db_client" | "db_session" | "audit" | "mgmt" | "predict" | "vector"
            | "work" | "chrome" => restart_pending.push((*key).to_string()),
            // 冻结段（v0.1.122 D4）：vars（部署期常量）/ oidc / db_query / db_trace / ws
            // 改动随热更生效会破坏「装配期冻结」红线或 WS 池代际语义——归 restart_pending，
            // 不再落入默认 applied 臂（旧代码的静默误标）。
            "vars" | "oidc" | "db_query" | "db_trace" | "ws" => {
                restart_pending.push((*key).to_string())
            }
            "server" => kept_listener.push((*key).to_string()),
            _ => applied.push((*key).to_string()),
        }
    }
    (applied, restart_pending, kept_listener)
}

/// manifests 锁 diff → applied 追加项（v0.1.122 D2 applied 契约，B6）：
/// 升级 = `-旧@v` + `+新@v`（先减后增）、新增 = `+name@ver`、卸载 = `-name@ver`，
/// 全量按模块名排序；模板侧断言按 op 符号解析（装期期望 +、卸期期望 -）。
pub(crate) fn lock_diff(
    old: &std::collections::BTreeMap<String, String>,
    new: &std::collections::BTreeMap<String, String>,
) -> Vec<String> {
    // (模块名, 是否减项) —— 同名先减后增。
    let mut out: Vec<(String, bool, String)> = Vec::new();
    for (m, v) in old {
        match new.get(m) {
            None => out.push((m.clone(), true, format!("-{m}@{v}"))),
            Some(v2) if v2 != v => {
                out.push((m.clone(), true, format!("-{m}@{v}")));
                out.push((m.clone(), false, format!("+{m}@{v2}")));
            }
            _ => {}
        }
    }
    for (m, v) in new {
        if !old.contains_key(m) {
            out.push((m.clone(), false, format!("+{m}@{v}")));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1).reverse()));
    out.into_iter().map(|(_, _, e)| e).collect()
}

/// 逐 release 树解 manifests 锁（v0.1.122 D1）：键 = 锁文件绝对路径，值 = 名→版本
/// （NotFound = 空锁，见 [`crate::manifest::load_lock`]）。dev 树无锁，跳过。
/// URL api 挂载**不进锁快照**（v0.2.8 裁决 #4）：resolve 对 URL 走 materialize
/// （缓存命中也重算整包 sha、新版本 = 阻塞下载），不得进锁快照路径；URL 内容以
/// doc 的 sha256 锚定，doc diff 本就触发换代。
pub(crate) fn release_locks(cfg: &Config, config_dir: &Path) -> Result<LockSnapshot, String> {
    let local_mounts: Vec<only_js::config::MountConf> = cfg
        .mounts
        .iter()
        .filter(|m| {
            m.api
                .as_deref()
                .is_none_or(|a| !only_js::config::is_http_url(a))
        })
        .cloned()
        .collect();
    let resolved = crate::app::resolve_mount_list(&local_mounts, config_dir)?;
    let mut out = HashMap::new();
    for m in resolved.iter().filter(|m| m.kind.api().is_some()) {
        let (d, ts) = m.kind.api().expect("filtered above");
        if ts {
            continue;
        }
        let lock_path = d.join("manifests.yaml");
        let lock = crate::manifest::load_lock(&lock_path)?;
        out.insert(lock_path, lock);
    }
    Ok(out)
}

/// per-file 变化判定（v0.1.122 D1，B18）：键集差或任一同键值差 = 变。
/// merged map 对「跨挂载移动」无感——检测必须逐文件，applied 才走 merged diff。
pub(crate) fn locks_changed(old: &LockSnapshot, new: &LockSnapshot) -> bool {
    if old.len() != new.len() {
        return true;
    }
    old.iter().any(|(k, v)| new.get(k).is_none_or(|v2| v2 != v))
}

/// 锁 map → 本代挂载模块清单（GET `_system/config` `modules` 键与 commit 参数
/// 共用，v0.1.122 Task 5）：跨树 merged（同名后者胜，与 applied 的 merged diff
/// 同口径），`name@ver` 按名排序。
fn lock_union_names(
    locks: &HashMap<PathBuf, std::collections::BTreeMap<String, String>>,
) -> Vec<String> {
    let merged: std::collections::BTreeMap<String, String> =
        locks.values().flat_map(|m| m.clone()).collect();
    merged
        .into_iter()
        .map(|(m, v)| format!("{m}@{v}"))
        .collect()
}
