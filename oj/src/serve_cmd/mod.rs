//! oj server 装配：config → 逐 db 开库（仅 sqlite）→ seed → manifest 校验 →
//! actor 池 → axum serve。start() 返回 (addr, join_handle)，main 与测试共用。

#![allow(clippy::collapsible_if)]
use std::collections::HashMap;
use std::net::SocketAddr;
use std::net::ToSocketAddrs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(crate) use only_js::bridge::PluginInfo;
use only_js::bridge::plugin_loader::blob_backend_connect;
use only_js::bridge::{BusBackendRegistry, DbBackendRegistry, ModuleIndex};
use only_js::bridge::{DataAccessor, EsBackend};
use only_js::config::{self, Config, LoadedConfig};

use crate::app::{App, ResourceProfiles};
use crate::args::ServeArgs;

/// API 前缀缺省常量（v0.1.58）：旧 `server.api_prefix` 键已删，CLI `-b` / 挂载折叠
/// 都回落此值——与删除前的 `ServerCfg::default().api_prefix` 同值（零 URL 变化）。
pub const DEFAULT_API_PREFIX: &str = "/v1/api";

mod daemon;
pub(crate) use daemon::{daemon_ready, daemonize};
// daemon_reexec_cmd 是 #[cfg(unix)] 项（打包形态双闸门只有 unix 有）；无门控再导出在
// Windows 编译下 E0432（000a57f3 同类坑）。消费方 supervisor/unix.rs 本身 cfg(unix)。
#[cfg(unix)]
pub(crate) use daemon::daemon_reexec_cmd;
mod hot_reload;
#[cfg(any(unix, windows))]
pub(crate) use hot_reload::{LockSnapshot, apply_lock_diff, release_locks};
pub(crate) use hot_reload::{diff_configs, serve_hot_reload_branch};
mod ojinfo;
pub use ojinfo::{OjInfo, assemble_for_info, assemble_ojinfo};
mod plugins;
pub(crate) use plugins::{
    assemble_plugins, check_ldap_cfg_sources, check_mail_cfg_sources, plugin_cfg,
};

/// CLI 挂载折叠（v0.1.58）：`--api-path d [-b B]` → upsert `{prefix: B, api: d}`
/// （B = `-b` > [`DEFAULT_API_PREFIX`]，**不再有全局 base**——挂载自带完整 prefix）；
/// `--app-path` 裸 `d` → upsert `{prefix: "/", web: d}`（按 CWD 预绝对化）、
/// `prefix=dir` → 同 prefix 条目替换否则追加。`-b` 无 `--api-path` → Err
/// （裸 -b 在挂载模型下无处附着，静默忽略等于部署假配置）。
pub(crate) fn fold_cli_mounts(cfg: &mut Config, a: &ServeArgs) -> Result<(), String> {
    if a.api_path.is_some() && a.module_root.is_some() {
        return Err(
            "--module-root and --api-path are mutually exclusive (both mean the source tree root)"
                .into(),
        );
    }
    // --module-root 与 --api-path 同为「源码树根」：-b 附着任一条都成立。
    if a.base.is_some() && a.api_path.is_none() && a.module_root.is_none() {
        return Err("--base/-b requires --api-path (api mounts carry their own prefix)".into());
    }
    if !a.app_path.is_empty() {
        fold_cli_app_paths(cfg, &a.app_path)?;
    }
    if let Some(d) = a.api_path.as_deref().or(a.module_root.as_deref()) {
        // URL api mount 只能经 config 的 mounts[].api 声明（含 sha256 完整性锚），
        // --api-path 仅接受本地目录（远程 tarball 在 CLI 折叠期无 sha256 上下文）。
        if only_js::config::is_http_url(d) {
            return Err(
                "--api-path does not accept URLs (declare remote dist via mounts[].api with sha256 in config.yaml)"
                    .into(),
            );
        }
        let prefix = resolve_app_prefix(a.base.as_deref().unwrap_or(DEFAULT_API_PREFIX))
            .map_err(|e| format!("--base: {e}"))?;
        let api = absolutize_cwd(
            &std::env::current_dir().map_err(|e| format!("resolve --api-path: {e}"))?,
            d,
        );
        let idx = cfg.mounts.iter().position(|m| {
            m.api.is_some() && resolve_app_prefix(&m.prefix).is_ok_and(|x| x == prefix)
        });
        let entry = config::MountConf {
            prefix,
            api: Some(api),
            web: None,
            spa: None,
            headers: Default::default(),

            ..Default::default()
        };
        match idx {
            Some(i) => cfg.mounts[i] = entry,
            None => cfg.mounts.push(entry),
        }
    }
    Ok(())
}

pub async fn run(a: ServeArgs) -> Result<(), String> {
    // --daemon：re-exec 自身（剥掉 --daemon）脱离终端后父进程即退；
    // 子进程日志照常落 server.logs_dir（console 默认关闭）。
    if a.daemon {
        return daemonize();
    }
    // daemon 子进程回传通道（`OJ_DAEMON_READY_FD` 存在即子进程）：启动成败经该 fd
    // 告知父进程——`ok` = 已监听；失败 = 真因。非 daemon 子进程 env 缺省，全 no-op。
    daemon_ready::init_from_env();
    let r = run_inner(a).await;
    if let Err(e) = &r {
        daemon_ready::fail(e);
    }
    r
}

async fn run_inner(a: ServeArgs) -> Result<(), String> {
    if crate::worker::is_supervised_worker() {
        return crate::worker::run_worker(a).await;
    }
    if crate::supervisor::should_supervise(a.config.as_deref(), a.config_dir.as_deref())? {
        return crate::supervisor::run(a).await;
    }
    run_legacy(a).await
}

/// v0.2.0 统一父子进程监督者入口（DSN 强制；YAML 默认开启，`OJ_SUPERVISOR=off` 回退单进程）。
pub(crate) fn resolve_module_index(a: &ServeArgs) -> Result<Option<Arc<ModuleIndex>>, String> {
    match a.module_root.as_deref() {
        None => Ok(None),
        Some(mr) => {
            let root = PathBuf::from(absolutize_cwd(
                &std::env::current_dir().map_err(|e| format!("resolve --module-root: {e}"))?,
                mr,
            ));
            if is_release(&root) {
                return Err(format!(
                    "--module-root is a source-tree option: {} is a release tree (contains manifests.yaml) — point it at the src tree, or drop --module-root",
                    root.display()
                ));
            }
            Ok(Some(Arc::new(only_js::bridge::resolve_roots(
                &root, true, None,
            )?)))
        }
    }
}

async fn run_legacy(a: ServeArgs) -> Result<(), String> {
    let t_run = std::time::Instant::now();
    let (mut cfg, top, config_dir) = load_cfg(a.config.as_deref(), true)?;
    // CLI 挂载折叠：--api-path / --module-root / --app-path 全部 upsert 进 cfg.mounts
    // （CLI 优先）。
    fold_cli_mounts(&mut cfg, &a)?;
    let module_index = resolve_module_index(&a)?;
    if let Some(p) = a.cert_path.clone() {
        cfg.server.certificate_path = p;
    }
    if let Some(p) = a.key_path.clone() {
        cfg.server.public_key_path = p;
    }
    // 准入门（规则 5）：mounts（config + CLI 折叠后）为空 → 报错提示。
    // 目录存在性统一由装配期 resolve_mounts fail-fast（含具体 prefix/条目序号）。
    admission_gate(&cfg)?;
    // primary api 树（tasks 目录 / 日志行展示用；解析细节由 from_config 统一裁决）。
    let (dir, ts, base) = match cfg
        .mounts
        .iter()
        .find_map(|m| m.api.as_ref().map(|d| (d.clone(), m.prefix.clone())))
    {
        Some((d, b)) => {
            let d = {
                let p = PathBuf::from(&d);
                if p.is_absolute() {
                    p
                } else {
                    config_dir.join(p)
                }
            };
            let ts = !is_release(&d);
            (d, ts, b)
        }
        None => {
            eprintln!("note: no api mount — serving web mount(s) only");
            (
                config_dir.join(".oj-static-only"),
                false,
                DEFAULT_API_PREFIX.into(),
            )
        }
    };
    // 初始化日志：目录默认 config 相对 ./logs，可在 server.logs_dir 配置；不存在自动创建。
    // 大小滚动参数 server.logs_max_bytes / logs_keep_files。
    let logs_dir = serve::logging::resolve_logs_dir(cfg.server.logs_dir.as_deref(), &config_dir);
    // 终端输出默认关闭（只落盘）；config 的 server.console_log 或 CLI `--console-log`
    // 任一打开即打开（「或」而非「覆盖」——两个入口都是「打开」语义，没有「关闭」的一方）。
    let console = cfg.server.console_log || a.console_log;
    serve::logging::init(
        &logs_dir,
        cfg.server.logs_max_m,
        cfg.server.logs_keep_files as usize,
        console,
    );
    let addr = to_socket_addrs_sync(&format!("{}:{}", cfg.server.host, cfg.server.port))?;
    let tasks_cfg = cfg.tasks.clone();
    let static_only = cfg.mounts.iter().all(|m| m.api.is_none());
    // 热更所需：已知 api 挂载 prefix（ReloadState 分流 _system 用）+ 配置路径（摘要回显）。
    let prefixes: Vec<String> = cfg
        .mounts
        .iter()
        .filter_map(|m| m.api.as_ref().map(|_| m.prefix.clone()))
        .collect();
    let config_path = a
        .config
        .as_deref()
        // `-c DSN` 时摘要/health 回显打码（health 匿名可访问），YAML 路径原样。
        .map(|raw| PathBuf::from(crate::config_policy::config_display_path(Some(raw))))
        .unwrap_or_else(|| config_dir.join("config.yaml"));
    // reload_api 开关须在读 cfg 前捕获（cfg 随后移入 App::from_config）。
    let reload_api = cfg.server.reload_api;
    // 热更触发槽（ojm PR-3）：槽指针此刻创建并随 from_config 冻结进 Extras/
    // StableState；内容在 ReloadState 构造 + set_executor 之后由
    // serve_hot_reload_branch 后填（槽位后填，解 App↔ReloadState 构造环）。
    let reload_slot = Arc::new(std::sync::OnceLock::new());
    let mut app = App::from_config(
        cfg,
        &top,
        &config_dir,
        false,
        &ResourceProfiles::default(),
        None,
        Some(reload_slot.clone()),
        module_index.clone(),
    )
    .await?;
    // 任务域事件化（PRD v2 §6/§9 阶段 1）：扫描 → 探测 loop_body 导出分流——
    // 有 loop_body = 池化模式（TaskPool，多任务共享有限 Worker）；无 = 存量 TLA
    // 监督模式（一任务一线程 + 退避重启，tasks.rs 原样）。两模式零迁移共存。
    let task_flag = app.tasks_flag();
    // 启动路径：换代闸直接开（无交接对手，立即可跑）。
    let task_pool = crate::tasks::assemble_tasking(
        &tasks_cfg,
        &dir,
        app.make_task_bridge(),
        task_flag.clone(),
        Arc::new(std::sync::atomic::AtomicBool::new(true)),
    )?;
    // 任务管理 API（PRD v2 §6.6）：有池（池化长任务/cron）才挂 `{base}/tasks`。
    if let Some(pool) = task_pool.pool.clone() {
        let state = app.tasks_api_state(pool.registry.clone(), Some(pool));
        app.merge_router(serve::tasks::tasks_router(&base, state));
    }
    // 全仓首个信号处理器（评审 F5/S2）：SIGINT/SIGTERM → 置停机 flag → HTTP 侧
    // with_graceful_shutdown 同信号排空在途请求；任务线程在 grace 内自然收场
    // （不退者由 run_task 内置看门狗强杀）。
    if reload_api {
        return serve_hot_reload_branch(
            &app,
            addr,
            &a,
            &top,
            &config_dir,
            &base,
            &dir,
            &ResourceProfiles::default(),
            task_flag.clone(),
            task_pool,
            static_only,
            ts,
            prefixes,
            config_path,
            reload_slot,
            module_index,
        )
        .await;
    }
    let (bound, h) = app
        .serve_graceful(
            addr,
            shutdown_signal(Arc::new(tokio::sync::Mutex::new(task_flag.clone()))),
        )
        .await?;
    // daemon 子进程：监听已绑定 = 启动成功落定，回传父进程（非 daemon 子进程 no-op）。
    daemon_ready::ok();
    println!(
        "oj serve listening on http://{bound}{} (dir={}, {}, startup {:?})",
        base,
        dir.display(),
        if static_only {
            "static-only"
        } else if ts {
            "dev/ts"
        } else {
            "release/js"
        },
        t_run.elapsed()
    );
    h.await.map_err(|e| format!("server task: {e}"))?;
    // 任务线程收场（flag 已置位；join 为阻塞调用，移交 blocking 池）：
    // 先存量 TLA 监督器，再池化 Worker（退出前尽力 teardown 全部会话）。
    let pool2 = task_pool.pool.clone();
    tokio::task::spawn_blocking(move || {
        if let Some(sup) = task_pool.sup {
            sup.shutdown();
        }
        if let Some(p) = pool2 {
            p.shutdown_and_join();
        }
    })
    .await
    .map_err(|e| format!("tasks shutdown: {e}"))?;
    // 停机 graceful drain（spec §6 ⑤）：HTTP 已停收、任务已收场后，排空在途邮件
    // （插件侧停收 → 等在途 job 跑完 → 销毁 transport）。超时只告警，不阻断退出。
    app.drain_mail(MAIL_DRAIN_TIMEOUT).await;
    Ok(())
}

/// 停机 mail drain 的总超时：在途投递本身已在插件侧受 `profile.timeout` 约束，
/// 这里给 10s 上限 —— 足够跑完正常在途投递，又不会让 SIGTERM 后的退出过程长期挂住。
const MAIL_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// 停机信号（spec §6 ①）：SIGINT（ctrl_c）与 SIGTERM 二选一（Windows 仅 ctrl_c）；
/// 命中即置停机 flag（任务循环检测退出；HTTP 侧随之排空）。
/// `flag` 是当前任务池停机 flag 的「运行时指向」：热更后 `do_reload` 会把它换成
/// 新一代池的 flag，故 SIGTERM 总是精确停机「在跑的那一代」池（spec §6 ⑤）。
async fn shutdown_signal(flag: Arc<tokio::sync::Mutex<Arc<std::sync::atomic::AtomicBool>>>) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
    eprintln!("shutdown: stop flag set — draining tasks and in-flight requests");
    flag.lock()
        .await
        .store(true, std::sync::atomic::Ordering::Relaxed);
}

/// 解析配置文件（v0.1.58 自 load_app_config 抽出）：`config` None 走统一搜索
/// （CWD 逐级向上 config.yaml，兜底 $HOME/.oj/config.yaml），未找到不报错——回落
/// 内置默认 Config（config_dir = CWD），纯静态 serve / 无后端 exec/test 等场景无需配置文件。
/// 返回附带 `top`（顶层全量段 JSON 形，已知 + 未知）：插件自报 config key 的 cfg 查找面
/// （撞宿主已知段名合法，spec Part 3；load_with_extra）。
pub fn load_cfg(
    config: Option<&str>,
    note_on_default: bool,
) -> Result<(Config, serde_json::Value, PathBuf), String> {
    match config::find_path(config)? {
        Some(path) => {
            let config_dir = config_dir_of(&path);
            let LoadedConfig { config, top } = config::load_with_extra(&path, &config_dir)
                .map_err(|e| format!("load config: {e}"))?;
            Ok((config, top, config_dir))
        }
        None => {
            if note_on_default {
                eprintln!(
                    "note: no config.yaml found (searched cwd upward, $HOME/.oj/config.yaml) — \
                     using built-in defaults"
                );
            }
            Ok((
                Config::default(),
                serde_json::Value::Object(Default::default()),
                std::env::current_dir().map_err(|e| format!("resolve cwd: {e}"))?,
            ))
        }
    }
}

/// 解析配置 + 服务目录 / api 前缀（v0.1.58 挂载模型）。server 折叠 CLI 挂载后自解析
/// （见 `fold_cli_mounts`）；test/migrate/exec/openapi 共用本函数，取值优先级：
/// - `--site <prefix>`：命中 api 挂载 → **只留这一条**（选树语义：迁移/路由都只对它；
///   折叠写回 `cfg.mounts`——下游 `App::from_config` 只看挂载）；命中 web 挂载 → Err
///   并列出全部 api prefix 供选；与 `-d`/`-b` 同给 → Err（互斥，不留含糊面）。
/// - 无 --site：显式 `-d`（按 CWD 绝对化，覆盖第一条 api 挂载的目录）> 第一条 api
///   挂载（目录已按 config_dir 解析）> 缺省搜索（自 config 同级逐级向上，每层 src
///   优先、dist 次之）。`-b` 改写第一条 api 挂载的前缀（无挂载 → 以该前缀新增）。
/// - ts = 目录即模式（`is_release`）。目录缺失不在此拦截：test/migrate 强依赖 api
///   目录、各自就地报错；from_config 对缺失目录全程容忍（模块扫描 NotFound = 空）。
/// - `--module-root`（v0.1.85）与 `-d` 同为「源码树根」，二者互斥；给了即在子树内
///   **递归**发现模块（模块名取 `manifest.yaml` 的 name），索引随结果一并返回。
pub fn load_app_config(
    config: Option<&str>,
    site: Option<&str>,
    dir_override: Option<&str>,
    base_override: Option<&str>,
    note_on_default: bool,
    module_root: Option<&str>,
) -> Result<AppConfig, String> {
    let (mut cfg, top, config_dir) = load_cfg(config, note_on_default)?;
    if dir_override.is_some() && module_root.is_some() {
        return Err(
            "--module-root and -d/--dir are mutually exclusive (both mean the source tree root)"
                .into(),
        );
    }
    if site.is_some() {
        if dir_override.is_some() || module_root.is_some() {
            return Err("--site and -d/--dir/--module-root are mutually exclusive".into());
        }
        if base_override.is_some() {
            return Err("--site and -b/--base are mutually exclusive".into());
        }
    }
    let resolved = crate::app::resolve_mounts(&cfg, &config_dir)?;
    let primary = resolved.iter().find_map(|m| {
        m.kind
            .api()
            .map(|(d, t)| (d.to_path_buf(), t, m.prefix.clone()))
    });
    // --site：选树。只保留选中的 api 挂载（web 挂载对 test/migrate/exec/openapi 无意义）。
    if let Some(s) = site {
        let want = resolve_app_prefix(s).map_err(|e| format!("--site: {e}"))?;
        let Some((dir, ts, prefix)) = resolved.iter().find_map(|m| {
            (m.prefix == want)
                .then_some(m.kind.api())
                .flatten()
                .map(|(d, t)| (d.to_path_buf(), t, m.prefix.clone()))
        }) else {
            let api_prefixes: Vec<&str> = resolved
                .iter()
                .filter(|m| m.kind.api().is_some())
                .map(|m| m.prefix.as_str())
                .collect();
            return Err(if resolved.iter().any(|m| m.prefix == want) {
                format!(
                    "--site {s:?} is a web mount — pick an api mount (available api prefixes: {api_prefixes:?})"
                )
            } else {
                format!("--site {s:?} not found (available api prefixes: {api_prefixes:?})")
            });
        };
        let picked = cfg
            .mounts
            .iter()
            .find(|m| m.api.is_some() && resolve_app_prefix(&m.prefix).is_ok_and(|x| x == prefix))
            .cloned();
        if let Some(m) = picked {
            cfg.mounts = vec![m];
        }
        return Ok(AppConfig {
            cfg,
            top,
            config_dir,
            dir,
            ts,
            base: prefix,
            module_index: None,
        });
    }
    // -d / --module-root：覆盖第一条 api 挂载的目录（无挂载 → 以默认前缀新增一条）。
    // 二者 clap 层已互斥，此处 `.or()` 只为「同一个语义、一个入口」——下游只认 dir。
    let dir = match dir_override.or(module_root) {
        Some(d) => {
            let p = absolutize_cwd(
                &std::env::current_dir().map_err(|e| format!("resolve cwd: {e}"))?,
                d,
            );
            match cfg.mounts.iter().position(|m| m.api.is_some()) {
                Some(i) => cfg.mounts[i].api = Some(p.clone()),
                None => cfg.mounts.push(config::MountConf {
                    prefix: base_override.unwrap_or(DEFAULT_API_PREFIX).to_string(),
                    api: Some(p.clone()),
                    web: None,
                    spa: None,
                    headers: Default::default(),

                    ..Default::default()
                }),
            }
            PathBuf::from(p)
        }
        None => match &primary {
            Some((d, _, _)) => d.clone(),
            // 无任何 api 挂载：兜底搜索（自 config 同级/CWD 向上，只认「像业务树」的
            // 候选——首层 */manifest.yaml、manifests.yaml 或空树；源码仓自己的 src/
            // 由此跳过）。无合格候选 → 占位路径（必然不存在，discover = 空 =
            // 零模块零路由），沿用纯静态 serve 的 `.oj-static-only` 同款模式：
            // exec 照常跑（纯脚本不需要表白名单，stderr 有 note），test/migrate/
            // schema diff 由各自的 dir 存在性检查给出明确报错。
            None => match search_api_dir(&config_dir) {
                Some(d) => d,
                None => {
                    let fallback = config_dir.join(".oj-no-api");
                    eprintln!(
                        "note: no plausible api dir found (searched upward from {} for a \
                         src/dist containing first-level */manifest.yaml, manifests.yaml, or \
                         an empty dir) — using {}; pass -d <dir> or -c a config with api mounts",
                        config_dir.display(),
                        fallback.display()
                    );
                    fallback
                }
            },
        },
    };
    // -b：改写第一条 api 挂载的前缀（无挂载 → 以该前缀新增一条指向解析出的目录）。
    let base = match base_override {
        Some(b) => {
            let p = resolve_app_prefix(b).map_err(|e| format!("--base: {e}"))?;
            match cfg.mounts.iter().position(|m| m.api.is_some()) {
                Some(i) => cfg.mounts[i].prefix = p.clone(),
                None => cfg.mounts.push(config::MountConf {
                    prefix: p.clone(),
                    api: Some(dir.to_string_lossy().into_owned()),
                    web: None,
                    spa: None,
                    headers: Default::default(),

                    ..Default::default()
                }),
            }
            p
        }
        None => primary
            .as_ref()
            .map(|(_, _, p)| p.clone())
            .unwrap_or_else(|| DEFAULT_API_PREFIX.to_string()),
    };
    // 模式判定一律看 `dir` 自身（-d/--module-root 覆盖后的目录），不看被覆盖前的
    // config 主挂载：否则 `-d dist` 指向缺锁的 release 产物树时会被当成 dev 树全扫
    // 首层目录（v0.2.9 fail-closed 门就绕过了）。`dir` 是绝对化路径；`is_release`
    // 只探测 `manifests.yaml` 存在性，与绝对/相对无关。
    let ts = !is_release(&dir);
    // --module-root：递归发现模块索引（模块名取 manifest.yaml 的 name，目录名不参与身份）。
    // 产物树（release）没有「模块根」概念——静默忽略会让下游以为生效了，故 fail-fast。
    let module_index = match module_root {
        None => None,
        Some(_) if !ts => {
            return Err(format!(
                "--module-root is a source-tree option: {} is a release tree (contains dist manifests.yaml) — point it at the src tree, or drop --module-root",
                dir.display()
            ));
        }
        Some(mr) => {
            let cwd = std::env::current_dir().map_err(|e| format!("resolve cwd: {e}"))?;
            let abs = PathBuf::from(absolutize_cwd(&cwd, mr));
            Some(Arc::new(only_js::bridge::resolve_roots(&abs, true, None)?))
        }
    };
    Ok(AppConfig {
        cfg,
        top,
        config_dir,
        dir,
        ts,
        base,
        module_index,
    })
}

/// `load_app_config` 的返回（v0.1.85：6 元组改为具名结构——加了模块索引后元组已
/// 长到读不出字段含义）。
pub struct AppConfig {
    pub cfg: Config,
    /// 顶层全量段 JSON（插件自报 config key 的查找面）。
    pub top: serde_json::Value,
    pub config_dir: PathBuf,
    /// api 树根（源码树 src / 产物树 dist）。
    pub dir: PathBuf,
    /// dev（ts）模式。
    pub ts: bool,
    /// URL 前缀（base）。
    pub base: String,
    /// 模块索引（`--module-root` 的递归发现结果）；None = 今日首层语义。
    pub module_index: Option<Arc<ModuleIndex>>,
}

/// 缺省 api 目录搜索（无 `-d`、无 api 挂载时的兜底）：自 config 同级（无 config 时
/// = CWD）起步逐级向上，每层 src 优先、dist 次之。候选须「像业务树」才被接受——
/// ≥1 个首层 `*/manifest.yaml`（dev 模块树）、含 `manifests.yaml`（release 产物锁）、
/// 或**无任何首层子目录**（空树：fresh 项目合法，discover = 零模块）；否则继续向上
/// ——本仓这类「祖先有非业务 `src/`」（如 Rust 源码树）由此跳过，不再让裸 `oj exec`
/// 在源码仓根爆出 `module 'bridge' missing manifest.yaml`（2026-10-10 用户实测）。
/// 全程无合格候选 → None（调用方报 service dir not found，不再回落编造的
/// `config_dir/src`——静默猜进错误的树然后把 discover 错误甩给用户，才是坑）。
fn search_api_dir(config_dir: &Path) -> Option<PathBuf> {
    let plausible = |d: &Path| -> bool {
        let Ok(entries) = std::fs::read_dir(d) else {
            return false;
        };
        let mut has_subdir = false;
        for e in entries.flatten() {
            if e.path().is_dir() {
                has_subdir = true;
                if e.path().join("manifest.yaml").is_file() {
                    return true; // dev 模块树
                }
            }
        }
        if !has_subdir {
            return true; // 空树（无首层子目录）：fresh 项目
        }
        d.join("manifests.yaml").is_file() // release 锁
    };
    let mut cur = Some(config_dir);
    while let Some(d) = cur {
        let src = d.join("src");
        if src.is_dir() && plausible(&src) {
            return Some(src);
        }
        let dist = d.join("dist");
        if dist.is_dir() && plausible(&dist) {
            return Some(dist);
        }
        cur = d.parent();
    }
    None
}

/// server 准入门（v0.1.58 规则 5）：mounts（config + CLI 折叠后）为空 → Err 提示。
/// 目录存在性不在此判——装配期 resolve_mounts 统一 fail-fast（含 prefix/条目序号）。
pub(crate) fn admission_gate(cfg: &Config) -> Result<(), String> {
    if cfg.mounts.is_empty() {
        return Err(
            "no mounts configured — add a top-level `mounts:` entry (one line = one URL \
             prefix + one api/web directory) or pass --api-path/--app-path"
                .to_string(),
        );
    }
    Ok(())
}

/// 相对路径按 `base`（CWD）绝对化；绝对路径原样。供 CLI `--app-path` 使用。
pub(crate) fn absolutize_cwd(base: &Path, p: &str) -> String {
    let path = Path::new(p);
    if path.is_absolute() {
        p.to_owned()
    } else {
        base.join(path).to_string_lossy().into_owned()
    }
}

/// CLI `--app-path` 折叠进 mounts（v0.1.58，可重复；语义沿用 v0.1.27 的两形态）：
/// - 裸 `dir`（至多一次）→ upsert `{prefix: "/", web: dir}`，按 CWD 预绝对化；
/// - `prefix=dir` → 同前缀 **web** 条目替换（保留 headers/spa）、否则追加（CLI 优先）。
///   prefix 过 `resolve_app_prefix` 规范化校验。
fn fold_cli_app_paths(cfg: &mut Config, entries: &[String]) -> Result<(), String> {
    let cwd = std::env::current_dir().map_err(|e| format!("resolve --app-path: {e}"))?;
    let mut bare: Option<&str> = None;
    for e in entries {
        match e.split_once('=') {
            None => {
                if bare.is_some() {
                    return Err("--app-path <dir> (bare) may appear at most once; use prefix=dir for additional sites".into());
                }
                bare = Some(e);
            }
            Some((prefix, dir)) => {
                let p = resolve_app_prefix(prefix)
                    .map_err(|e| format!("--app-path prefix {prefix:?}: {e}"))?;
                upsert_web(cfg, &p, absolutize_cwd(&cwd, dir));
            }
        }
    }
    if let Some(dir) = bare {
        upsert_web(cfg, "/", absolutize_cwd(&cwd, dir));
    }
    Ok(())
}

/// 同前缀 web 条目替换（保留 headers/spa——CLI 只覆盖目录）、否则追加（规范化口径：
/// config 侧可能带尾斜杠等未规范形态）。
fn upsert_web(cfg: &mut Config, prefix: &str, dir: String) {
    let idx = cfg
        .mounts
        .iter()
        .position(|m| m.web.is_some() && resolve_app_prefix(&m.prefix).is_ok_and(|x| x == prefix));
    match idx {
        Some(i) => {
            cfg.mounts[i].web = Some(dir);
            cfg.mounts[i].prefix = prefix.to_string();
        }
        None => cfg.mounts.push(config::MountConf {
            prefix: prefix.to_string(),
            api: None,
            web: Some(dir),
            spa: None,
            headers: Default::default(),

            ..Default::default()
        }),
    }
}

/// 静态挂载前缀归一（挂载 `prefix`，`/` 允许）：必须以 `/` 开头；尾斜杠剪除；
/// 剪完为空 → "/"（根）。非法（不以 `/` 开头）→ Err fail-fast。
pub fn resolve_app_prefix(cfg: &str) -> Result<String, String> {
    if !cfg.starts_with('/') {
        return Err(format!("mount prefix must start with '/': {cfg:?}"));
    }
    let trimmed = cfg.trim_end_matches('/');
    Ok(if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    })
}

/// 模式判定：服务目录含 `manifests.yaml`（oj build 锁文件）→ release 产物树。
/// src 源码树无此文件 → dev。两类目录形态互斥，判据确定。
pub fn is_release(dir: &Path) -> bool {
    dir.join("manifests.yaml").is_file()
}

/// 装配并监听（port=0 → 随机端口，测试用）。维持旧签名（返回 (SocketAddr, JoinHandle)），
/// 现有 `cargo test` 端口 0 + reqwest 用例零改动——内部把 `(base, dir)` 折成一条 api
/// 挂载后委托 `App::from_config` + `App::serve`（ts 由目录内容自动判定）。
pub async fn start(
    mut cfg: Config,
    config_dir: &Path,
    dir: PathBuf,
    base: String,
) -> Result<(SocketAddr, tokio::task::JoinHandle<()>), String> {
    let addr = to_socket_addrs_sync(&format!("{}:{}", cfg.server.host, cfg.server.port))?;
    cfg.mounts.push(config::MountConf {
        prefix: base,
        api: Some(dir.to_string_lossy().into_owned()),
        web: None,
        spa: None,
        headers: Default::default(),

        ..Default::default()
    });
    // top 传 Null：测试入口不依赖顶层未知段（config key 解析），保持旧签名零改动。
    // 槽位 None：cargo test 环境性入口无热更执行器（fail-closed）。
    let app = App::from_config(
        cfg,
        &serde_json::Value::Null,
        config_dir,
        false,
        &ResourceProfiles::default(),
        None,
        None,
        None,
    )
    .await?;
    app.serve(addr).await
}

/// config 文件的父目录（即 project_root）。bare 文件名（`parent()==""`）回落当前目录，
/// 避免 config_dir 为空 → `canonicalize("")` 失败 → project_root 钳制静默失效。
pub(crate) fn config_dir_of(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf()
}

/// `host:port` → 首个解析地址（阻塞式，仅启动调用一次）。
fn to_socket_addrs_sync(s: &str) -> Result<SocketAddr, String> {
    s.to_socket_addrs()
        .map_err(|e| format!("resolve {s}: {e}"))?
        .next()
        .ok_or_else(|| format!("resolve {s}: no addresses"))
}

/// blob 命名多后端装配：逐条目构造（local root 相对 config_dir 绝对化；
/// s3 经 blob 插件 vtable connect，cfg 按值 JSON 透传）。配置声明即必须成功注册，
/// 缺一启动期报错（fail fast，spec §2）。driver != local 且无 blob 插件 → fail fast。
pub async fn assemble_blobs(
    section: &config::BlobSection,
    config_dir: &Path,
    base: &str,
    blob_vt: Option<&'static oj_plugin_ffi::BlobBackendVtable>,
    blob_profile: Option<&str>,
) -> Result<Arc<only_js::bridge::blob::BlobRegistry>, String> {
    let mut r = only_js::bridge::blob::BlobRegistry::new();
    for (name, c) in section.entries()? {
        let backend: Arc<dyn only_js::bridge::BlobBackend> = match c.driver.as_str() {
            "local" => {
                let root = Path::new(&c.root);
                let root = if root.is_absolute() {
                    root.to_path_buf()
                } else {
                    config_dir.join(root)
                };
                Arc::new(
                    only_js::bridge::LocalBlob::named(&name, &root, base)
                        .map_err(|e| format!("blob '{name}': {e}"))?,
                )
            }
            "s3" => {
                let vt = blob_vt.ok_or_else(|| {
                    format!("blob '{name}': driver 's3' requires the oj-blob-s3 plugin (run `cargo xtask plugin blob-s3`)")
                })?;
                let cfg_json = serde_json::to_string(&c)
                    .map_err(|e| format!("blob '{name}': serialize cfg: {e}"))?;
                blob_backend_connect(vt, &name, &cfg_json)
                    .await
                    .map_err(|e| format!("blob '{name}': {e}"))?
            }
            other => {
                return Err(format!(
                    "blob '{name}': driver must be local|s3, got {other:?}"
                ));
            }
        };
        r.register(&name, backend)
            .map_err(|e| format!("blob '{name}': {e}"))?;
    }

    // CLI `--blob <profile>`：将指定命名 profile 设为字面 "default" 的解析目标。
    // 仅当注册表非空（已声明 blob 后端）且 profile 存在时生效；选错直接 fail-fast。
    if let Some(p) = blob_profile {
        if !r.names().is_empty() {
            if r.get(p).is_none() {
                return Err(format!(
                    "blob profile '{p}' not declared (available: {:?})",
                    r.names()
                ));
            }
            r.set_default_alias(p).map_err(|e| format!("blob: {e}"))?;
        }
    }

    Ok(Arc::new(r))
}

/// 逐 db 开库（server/build 共用）：经注册表按 scheme 认领，错误文案带库名。
pub async fn connect_dbs(
    cfg_db: &HashMap<String, String>,
    registry: &only_js::bridge::DbBackendRegistry,
    config_dir: &Path,
) -> Result<HashMap<String, Arc<dyn DataAccessor>>, String> {
    let mut dbs = HashMap::new();
    for (name, dsn) in cfg_db {
        let acc = registry
            .connect(dsn, config_dir)
            .await
            .map_err(|e| format!("open db '{name}': {e}"))?;
        dbs.insert(name.clone(), acc);
    }
    Ok(dbs)
}

/// 装配产物：插件注册的后端槽位（es 键选单后端 + db 认领式注册表 + blob 键选
/// 单后端 vtable 槽 + bus 键选注册表 + kv 键选单 vtable 槽）。
#[derive(Default)]
pub struct Registries {
    pub es: Option<Arc<dyn EsBackend>>,
    pub dbs: DbBackendRegistry,
    /// 插件 blob vtable（Task 4.2：单槽位，多 blob 插件注册冲突 fail fast；s3 驱动
    /// 经它 connect，装配期逐后端调用）。
    pub blob: Option<&'static oj_plugin_ffi::BlobBackendVtable>,
    /// bus 键选注册表（Task 4.3：内置 local + 插件 kafka/rabbitmq 工厂；kind 冲突 fail fast）。
    pub bus: BusBackendRegistry,
    /// kv 键选单 vtable 槽（Task 4.4：redis.default 声明 → 经插件 connect；
    /// 未声明仍 InMemoryKV 内置兜底；多 kv 插件注册冲突 fail fast）。
    pub kv: Option<&'static oj_plugin_ffi::KVStoreVtable>,
    /// auth 键选单 vtable 槽（auth 解耦：cfg [auth] 声明 → 必须恰有一个 auth 插件，
    /// 缺失/多插件冲突都 fail fast；未声明时插件槽位不进 Pipeline）。
    pub auth: Option<&'static oj_plugin_ffi::AuthGuardVtable>,
    /// mq 命名客户端 vtable 表（spec 2026-09-07：插件名 bus-<kind> 路由；
    /// kafkas:/rabbits: 段声明 → 按名找 vtable → connect 出命名实例）。
    pub mq: Vec<(String, &'static oj_plugin_ffi::MqVtable)>,
    /// mail 键选单 vtable 槽（mail 轴，spec 2026-09-15）：smtp: 段 + 恰一个 mail 插件
    /// → 装配层构造 `FfiMailBackend`（`app::build_mail_backend`）；多 mail 插件注册冲突
    /// fail fast。未加载插件时保持 None（`mail.*` 报未配置，不降级）。
    pub mail: Option<&'static oj_plugin_ffi::MailVtable>,
    /// ldap 键选单 vtable 槽（ldap 轴）：ldap: 段 + 恰一个 ldap 插件
    /// → 装配层构造 `FfiLdapBackend`（`app::build_ldap_backend`）；多 ldap 插件注册冲突
    /// fail fast。未加载插件时保持 None（`ldap.*` 报未配置，不降级）。
    pub ldap: Option<&'static oj_plugin_ffi::LdapVtable>,
    /// 泛型轴（插件自报的非类型化轴，不在 plugin_loader::TYPED_AXES 内）：
    /// (轴名, 插件名, vtable)；跨插件同名冲突在 build_registries fail fast。
    pub generic: Vec<(String, String, &'static oj_plugin_ffi::GenericVtable)>,
    /// U-15：`mgmt.axes` 收编的管理面泛型轴（**不进**公开 `generic`——特权旁路封堵）。
    pub mgmt_generic: Vec<(String, String, &'static oj_plugin_ffi::GenericVtable)>,
    /// REQ-PREDICT（v0.1.145）：`predict.axis`（默认 "predict"）收编的预测引擎轴
    /// （**不进**公开 `generic`——`axis()` 不可达，只可经 `predict.run` 网关触达）。
    pub predict_generic: Vec<(String, String, &'static oj_plugin_ffi::GenericVtable)>,
    /// REQ-HNSW（v0.1.159）：`vector.axis`（默认 "vector"）收编的向量后端轴
    /// （**不进**公开 `generic`——`axis()` 不可达，只可经 `vector.*` 网关触达）。
    pub vector_generic: Vec<(String, String, &'static oj_plugin_ffi::GenericVtable)>,
}

#[cfg(test)]
#[path = "serve_cmd_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "serve_cmd_hot_reload_tests.rs"]
mod hot_reload_tests;
