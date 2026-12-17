#![allow(clippy::needless_borrow)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use only_js::bridge::{Bridge, ModuleIndex};
use only_js::bridge::{PerGenAssembly, StableState};
use only_js::config::{self, Config};
use only_js::contract::{InputContract, InputContractRegistry};
use serve::actor::JsActor;
use serve::routes;
use serve::ws;
use tokio::task::JoinHandle;
use tower::util::ServiceExt;

use crate::manifest;

use super::assemble::*;
use super::gates::*;
use super::legacy_view::*;
use super::mounts::*;
use super::{App, Backend, DISPATCH_TIMEOUT, ResourceProfiles};

impl App {
    /// 装配并构造（原 `start` 逻辑搬入）。唯一构造一处 `StableState`，同时被 actor 工厂与
    /// 测试运行时引用，保证 db/bus/kv 跨家族为同一组 Arc（修正 #2）。
    ///
    /// 23 步的顺序即语义（见 [docs/modules/04-oj-cli.md]）；其中自成一体的步骤已抽为
    /// 私有函数（connect_kv / ownership_deny_of / build_schema_and_modules /
    /// build_jwt_and_oidc / resolve_static_sites / load_cert_with_watcher）。
    #[allow(clippy::too_many_arguments)]
    pub async fn from_config(
        cfg: Config,
        top: &serde_json::Value,
        config_dir: &Path,
        fixtures: bool,
        // profiles：各资源根 key 的默认 profile 选择（对应 `oj test`/`oj exec` 的
        // `--db`/`--redis`/`--blob`/`--es`/`--broker`/`--kafka`/`--rabbit`）。字面 "default"
        // 的调用改指向所选 profile；迁移 / seed / fixtures / schema 内省一并跟随。
        profiles: &ResourceProfiles,
        // 热更复用：Some(旧 Backend) → 跳过 `assemble_backend`（不重建任何后端连接池，
        // 不二次 init 插件），仅重建路由层 + 任务池 + JS 模块树；None = 现状零变化。
        reuse_backend: Option<Arc<Backend>>,
        // 热更触发槽（ojm PR-3）：`oj serve` 传入共享槽 Arc，穿参至 `assemble_backend`
        // → Extras/StableState（同一 Arc，槽位后填）。热更复用路径不重建 Extras——
        // 复用的 Backend 已持有同一槽 Arc，槽内容跨代持续有效；形参仅为签名统一。
        reload_slot: Option<Arc<only_js::bridge::reload_bridge::ReloadSlot>>,
        // 模块索引（v0.1.85 `--module-root`）：None = 今日布局（源树首层子目录 = 模块根）。
        // 装配期构造一次并注入 StableState / Extras —— 运行期别名、schema 归属、迁移、
        // seed、路由共用同一份「哪个目录是模块」的判定。
        module_index: Option<Arc<ModuleIndex>>,
    ) -> Result<App, String> {
        self::App::from_config_as_worker(
            cfg,
            top,
            config_dir,
            fixtures,
            profiles,
            reuse_backend,
            reload_slot,
            module_index,
            0,
        )
        .await
    }

    /// 监督者 worker 装配入口（v0.2.0）：`worker_index > 0` 跳过启动迁移与 seed 重放，
    /// 防止多 worker 并发改库（`verify` 亦仅在 0 号槽执行，非 0 号信任首代门禁）。
    #[allow(clippy::too_many_arguments)]
    pub async fn from_config_as_worker(
        cfg: Config,
        top: &serde_json::Value,
        config_dir: &Path,
        fixtures: bool,
        profiles: &ResourceProfiles,
        reuse_backend: Option<Arc<Backend>>,
        reload_slot: Option<Arc<only_js::bridge::reload_bridge::ReloadSlot>>,
        module_index: Option<Arc<ModuleIndex>>,
        worker_index: usize,
    ) -> Result<App, String> {
        // 挂载解析（v0.1.58）：结构校验（程序化构造的 cfg 不经 load 层，这里兜底）→
        // 归一 / canonicalize / 逐条目 dev-release（规则 4）。primary = 第一条 api 挂载
        // （base/loader 全局 ts 取自它；迁移/seed/fixtures 逐 api 树循环）；纯静态时
        // api 功能未启用——占位路径（模块扫描 NotFound = 空 = 无路由）。
        config::validate_mounts(&cfg.mounts)?;
        let resolved = resolve_mounts(&cfg, config_dir)?;
        let primary = resolved
            .iter()
            .find_map(|m| m.kind.api().map(|(d, t)| (d.to_path_buf(), t)));
        let (_dir, ts, base) = match primary {
            Some((d, t)) => (
                d,
                t,
                resolved
                    .iter()
                    .find(|m| m.kind.api().is_some())
                    .map(|m| m.prefix.clone())
                    .unwrap_or_default(),
            ),
            None => (
                config_dir.join(".oj-static-only"),
                false,
                crate::serve_cmd::DEFAULT_API_PREFIX.to_string(),
            ),
        };
        let trees: Vec<(PathBuf, bool)> = resolved
            .iter()
            .filter_map(|m| m.kind.api().map(|(d, t)| (d.to_path_buf(), t)))
            .collect();
        // 后端装配（spec §2.2 归属表）：StableState 唯一构造点，HTTP 步全在下方。
        // 热更复用：Some(旧 Backend) → 跳过 assemble_backend（不重建连接池、不二次 init 插件）。
        let reused = reuse_backend.is_some();
        let backend = match reuse_backend {
            Some(b) => b,
            None => Arc::new(
                assemble_backend(
                    &cfg,
                    top,
                    config_dir,
                    &trees,
                    &base,
                    ts,
                    profiles,
                    reload_slot,
                    module_index.clone(),
                    false,
                )
                .await?,
            ),
        };
        let stable = backend.stable().clone();
        // 影子装配（v0.1.122 D3，仅复用路径）：重跑 build_schema_and_modules（与
        // 冷启动**同一函数**，D「重建同源」红线），产出新一代 registry/modules +
        // tenant 三旗标，暂存 pending **不 swap**——do_reload 在 commit 后单指针换，
        // 失败路径（含抢注拦截）零指针移动 = 零副作用。
        let pending_assembly = if reused {
            let sql_guard = sql_guard_of(&cfg);
            let (registry, modules) = build_schema_and_modules(
                &trees,
                sql_guard,
                &cfg.tenant.shared_allow,
                module_index.as_deref(),
            )
            .await?;
            let asm = PerGenAssembly {
                registry: Arc::new(registry),
                modules,
                sql_guard,
                ownership_deny: ownership_deny_of(&cfg)?,
                allow_as_tenant: cfg.tenant.allow_as_tenant,
            };
            check_platform_squatting(&stable, &asm)?;
            Some(asm)
        } else {
            None
        };
        // 停机 flag（spec §6）：App 持有，信号处理器置位；任务 Bridge 的 Extras 注
        // Some(flag)（HTTP actor 桥注 None——消费会话归属评审 M2）。HTTP 层创建。
        let tasks_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let make_bridge = {
            let backend = backend.clone();
            move || backend.make_bridge()()
        };
        let make_task_bridge = backend.make_task_bridge(tasks_flag.clone());
        let auth = backend.auth_guard().cloned();
        // 证书必配门禁（无逃生口）：两个证书路径必须都配齐才启动，否则 fail-fast。
        // 证书校验不可被 config 或 CLI 关闭——任何绕过都会违背证书强制校验的初衷。
        if !cfg.server.cert_paths_configured() {
            return Err("certificate is mandatory but not configured \
                 (set server.public_key_path + server.certificate_path; \
                 no config or flag can skip certificate validation)"
                .to_string());
        }
        // 匿名路径条目校验（v0.1.23）：`one_layer` 只对尾 "/*" 条目有意义（fail-fast）。
        config::validate_anon_paths(&cfg)?;
        config::validate_server_limits(&cfg)?;
        // 分相位耗时锚点（冷启动优化前置测量）：自迁移门禁起累计，逐相位打印——
        // 重启慢的真凶靠这份数据定位，不靠猜。
        let t_asm = std::time::Instant::now();
        // 迁移门禁（§4.6，先于 seed）：dev 默认 auto（apply），release 默认 verify
        // （M003/M004 校验，账本落后拒启）；`migrate_on_start: off` 为逃生门。
        // 热更路径强制 verify-only（dev 默认 auto-apply 会打生产库，§5 ②）。
        let gate = if reused || worker_index > 0 {
            "off"
        } else {
            migrate_gate_of(&cfg, ts)
        };
        let db_key: &str = profiles.db.as_deref().unwrap_or("default");

        run_migrate_and_seed(
            &stable,
            &trees,
            gate,
            db_key,
            reused,
            worker_index,
            fixtures,
            module_index.as_deref(),
            &t_asm,
        )
        .await?;

        // ext_boot 预热：建 runtime 并跑完 boot，失败即 `Err`（真·启动失败）。
        // 必须前移到建表之前 —— 否则 boot 错误只能借 dev 内省的间接失败暴露，而
        // `bridge_introspector` 会把线程 panic 吞成路由 failure（装配层只 warn 不致命，
        // 结果「路由全空、服务照常监听」）。
        if stable.boot.is_some() {
            prewarm_boot(make_bridge.clone())?;
            eprintln!("oj: startup: ext_boot prewarm {:?}", t_asm.elapsed());
        }

        let tables = build_route_tables(
            &cfg,
            &resolved,
            make_bridge.clone(),
            reused,
            module_index.as_deref(),
            &t_asm,
        )?;
        register_input_contracts(&backend, &tables, cfg.server.schema_validation)?;

        let n = cfg.server.pool_size.max(1) as usize;
        // 通配语义 v0.1.20 收紧的迁移提示（v0.1.23 起按影响面判定）：必须等路由表就绪，
        // 才能判「改 `**` 是否会真多命中」（见 warn_legacy_tail_wildcards）。
        // 多挂载：每张表按**自己的挂载前缀**剥 base。
        let route_views: Vec<String> = tables
            .iter()
            .flat_map(|(prefix, table)| {
                table
                    .listing()
                    .iter()
                    .map(|r| anon_view_of_route(&r.pattern, prefix))
                    .collect::<Vec<_>>()
            })
            .collect();
        warn_legacy_tail_wildcards(&cfg, &route_views);
        let timeout = config::parse_duration(&cfg.server.timeout).ok();
        // actor 池：bridges 与 WS 连接共享同一 Bus 与 Extras。
        let actor = JsActor::pool(n, make_bridge.clone());
        // bridge.call 内部分发隔离池（v0.1.131 上游 R7）：目标 endpoint 在独立
        // actor 池上执行——handler 自环代理（fetch 回环）不再与公共池竞争槽位，
        // 并发 ≥ pool_size 不再死锁。尺寸缺省跟随 pool_size；线程置位
        // ON_INTERNAL_POOL 作为二级嵌套护栏（内部分发的 handler 再 call → 503）。
        let dn = cfg
            .server
            .dispatch_pool_size
            .map(|v| v.max(1) as usize)
            .unwrap_or(n);
        let dispatch_actor = JsActor::pool(dn, serve::internal::mark_internal(make_bridge.clone()));

        let router = build_http_router(
            &cfg,
            config_dir,
            resolved,
            tables,
            make_bridge.clone(),
            actor,
            dispatch_actor,
            timeout,
            &auth,
            profiles,
            &stable,
            module_index.as_deref(),
        )?;

        Ok(App {
            router,
            bus: stable.bus.clone(),
            stable,
            backend,
            base,
            tasks_flag,
            make_task_bridge,
            auth_guard: auth,
            tenant_header: cfg.tenant.enable.then(|| cfg.tenant.header_key.clone()),
            tenant_anon: config::anon_paths(&cfg.tenant.anonymous_paths),
            pending_assembly,
        })
    }
}

/// 相位：迁移门禁执行 + seed 重放 + fixtures（gate 已在主流程判定；热更/非 0 号
/// worker 跳过迁移与 seed 的语义由 gate 值与 worker_index 表达）。
#[allow(clippy::too_many_arguments)]
async fn run_migrate_and_seed(
    stable: &StableState,
    trees: &[(PathBuf, bool)],
    gate: &str,
    db_key: &str,
    reused: bool,
    worker_index: usize,
    fixtures: bool,
    module_index: Option<&ModuleIndex>,
    t_asm: &std::time::Instant,
) -> Result<(), String> {
    match gate {
        "auto" => {
            // v0.1.58 多挂载：逐 api 树 apply + reconcile（同一目标库；表名冲突由
            // build_schema_and_modules 的 S002 先行拦截，走不到这里）。
            for (tdir, tts) in trees {
                crate::migrate::apply_all(stable.dbs.get(db_key), tdir, *tts, false, module_index)
                    .await?;
                for l in crate::schema::reconcile_all(
                    stable.dbs.get(db_key).map(|a| a.as_ref()),
                    tdir,
                    *tts,
                    db_key,
                    module_index,
                )
                .await?
                {
                    eprintln!("schema: {l}");
                }
            }
        }
        "verify" => {
            for (tdir, tts) in trees {
                crate::migrate::verify_all(stable.dbs.get(db_key), tdir, *tts, module_index)
                    .await?;
            }
        }
        "off" => {}
        other => {
            return Err(format!(
                "server.migrate_on_start: illegal value {other:?} (auto|verify|off)"
            ));
        }
    }
    eprintln!("oj: startup: migrate gate ({gate}) {:?}", t_asm.elapsed());
    // 种子重放（P0）：各 api 树的模块 seed.sql（§8-1）。热更复用时不重放
    // （种子是一次性初始化，重载不应再灌库，§5 ②）。
    if !reused && worker_index == 0 {
        for (tdir, _) in trees {
            crate::seed::replay_all(stable.dbs.get(db_key), tdir, module_index).await?;
        }
        eprintln!("oj: startup: seed replay {:?}", t_asm.elapsed());
    }
    // fixtures/ 演示数据（§4.5）：仅 oj test（fixtures=true）灌入；server 不灌。
    if fixtures {
        for (tdir, tts) in trees {
            let modules = crate::manifest::discover(tdir, *tts, module_index)?;
            crate::migrate_cmd::load_fixtures(stable.dbs.get(db_key), &modules).await?;
        }
        eprintln!("oj: startup: fixtures {:?}", t_asm.elapsed());
    }
    Ok(())
}

/// 相位：路由表构建（dev 内省 / release 锁文件聚合）+ 失败汇总打印 + 声明审计。
fn build_route_tables<MB: Fn() -> Bridge + Send + Sync + Clone + 'static>(
    cfg: &Config,
    resolved: &[ResolvedMount],
    make_bridge: MB,
    reused: bool,
    module_index: Option<&ModuleIndex>,
    t_asm: &std::time::Instant,
) -> Result<Vec<(String, routes::RouteTable)>, String> {
    // 路由表：逐 api 挂载构建（v0.1.58 多挂载）。dev 启动内省 .route 声明；
    // release 聚合该树 manifests.yaml（pattern = /{挂载prefix}/{e.pattern}）。
    let mut tables: Vec<(String, routes::RouteTable)> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    for m in resolved.iter().filter(|m| m.kind.api().is_some()) {
        let (prefix, mdir, mts) = match m.kind.api() {
            Some((d, t)) => (m.prefix.as_str(), d, t),
            None => unreachable!("filtered above"),
        };
        let (table, mount_failures) = if mts {
            for md in manifest::load_modules(mdir, Some(&cfg.tasks.dir), module_index)? {
                eprintln!("module {} v{} — {}", md.name, md.version, md.desc);
            }
            routes::RouteTable::build(
                prefix,
                mdir,
                mts,
                module_index,
                routes::bridge_introspector(make_bridge.clone()),
            )
        } else {
            let lock = manifest::load_lock(&mdir.join("manifests.yaml")).map_err(|e| {
                format!(
                    "release mode: {}: {e}",
                    mdir.join("manifests.yaml").display()
                )
            })?;
            if lock.is_empty() {
                // 空锁门（v0.1.122 D3）：冷启动拒绝、复用路径（卸载全部）放行。
                release_route_lock_check(&lock, reused).map_err(|e| {
                    format!(
                        "release mode: {}: {e}",
                        mdir.join("manifests.yaml").display()
                    )
                })?;
            }
            let reader = routes::bridge_default_reader(make_bridge.clone());
            let mut entries = Vec::new();
            let b = prefix.trim_matches('/');
            for (module, version) in &lock {
                manifest::validate_module(module).map_err(|e| format!("manifests.yaml: {e}"))?;
                manifest::validate_version(version).map_err(|e| format!("manifests.yaml: {e}"))?;
                let mdir = mdir.join(format!("{module}-{version}"));
                let mf = mdir.join("manifest.yaml");
                if !mf.is_file() {
                    return Err(format!(
                        "release mode: {} missing — run `oj build {module}`",
                        mf.display()
                    ));
                }
                let m = manifest::parse_one(&mf)?;
                if m.name != *module {
                    return Err(format!(
                        "manifest name {:?} != module {module:?} (in {})",
                        m.name,
                        mf.display()
                    ));
                }
                // version 一致性（http.module.version 的正确性前提）：manifest 的
                // version 必须等于目录后缀 <module>-<version>。错位/手改的 dist
                // manifest 会让 http.module.version 与真实加载版本静默不符——
                // 正是该注入要防的误判源，与 name 校验同款 fail-fast。
                if m.version != *version {
                    return Err(format!(
                        "manifest version {:?} != directory suffix {version:?} (in {}) — stale or hand-edited dist? run `oj build`",
                        m.version,
                        mf.display()
                    ));
                }
                eprintln!("module {} v{} — {}", m.name, m.version, m.desc);
                let rjs = mdir.join("routes.js");
                let v = reader(&rjs)
                    .map_err(|e| format!("load {}: {e} — run `oj build` first", rjs.display()))?;
                for e in routes::entries_from_value(&v) {
                    entries.push(routes::RouteEntry {
                        method: e.method,
                        pattern: format!("/{b}/{}", e.pattern.trim_matches('/')),
                        file: format!("{module}-{version}/{}", e.file),
                        handler: e.handler,
                        schema: e.schema,
                    });
                }
            }
            let (table2, failures2) = routes::RouteTable::from_entries(mdir, &entries);
            if !failures2.is_empty() {
                return Err(format!("release routes: {}", failures2.join("; ")));
            }
            (table2, Vec::new())
        };
        failures.extend(mount_failures);
        tables.push((prefix.to_string(), table));
    }
    eprintln!("oj: startup: route tables {:?}", t_asm.elapsed());
    for f in &failures {
        if let Some(w) = f.strip_prefix("warning: ") {
            eprintln!("warn: route: {w}");
        } else {
            eprintln!("error: route: {f}");
        }
    }
    let n_err = failures
        .iter()
        .filter(|f| !f.starts_with("warning: "))
        .count();
    if n_err > 0 {
        eprintln!("warn: {n_err} route declaration(s) skipped (see errors above)");
    }
    // 路由统计（v0.1.27 起替代逐行三列清单；v0.1.58 跨挂载汇总）：一行汇总；
    // 错误/冲突的具体路由信息由上方 failures 循环逐条输出。
    let method_rows = tables.iter().map(|(_, t)| t.listing().len()).sum::<usize>();
    let patterns = tables
        .iter()
        .flat_map(|(_, t)| t.listing())
        .map(|r| &r.pattern)
        .collect::<std::collections::HashSet<_>>()
        .len();
    let files = tables.iter().map(|(_, t)| t.grouped().len()).sum::<usize>();
    eprintln!("routes: {method_rows} method-row(s), {patterns} pattern(s), {files} api file(s)");
    // `.schema` 声明合法性审计（v0.1.70）：RouteRow.schema 是唯一真源（dev 内省 /
    // release routes.js 都汇到这里）。非法声明必须**硬失败** —— 不得退化为
    // 「记一条 failure 继续跑」，那等于把声明悄悄变成不生效的东西。
    //
    // **不受 `server.schema_validation` 开关影响**：开关管的是「是否执行运行期校验」，
    // 不是「声明是否合法」。逃生门是给「规则误杀合法流量」准备的，不是给代码写错
    // 准备的——写错了就别让它起来，否则拼错的通道还在裸奔、下游还拿 openapi.json
    // 去生成 client。
    for (_, table) in &tables {
        table.audit_schemas()?;
    }
    Ok(tables)
}

/// 相位：`.schema` 入参契约登记（审计已过，此处只登记运行期要执行的那部分）。
fn register_input_contracts(
    backend: &Backend,
    tables: &[(String, routes::RouteTable)],
    enabled: bool,
) -> Result<(), String> {
    // 入参契约装配（v0.1.44）：审计已过，此处只登记运行期要执行的那部分。
    if enabled {
        let mut reg = InputContractRegistry::new();
        for (_, table) in tables {
            for row in table.listing() {
                let Some(sv) = row.schema.clone() else {
                    continue;
                };
                let file = table.file_path(row.file).to_path_buf();
                let contract = InputContract::try_new(
                    sv.get("params").cloned(),
                    sv.get("query").cloned(),
                    sv.get("body").cloned(),
                    &mut Vec::new(),
                )
                .map_err(|e| {
                    format!(
                        "invalid `.schema` on {} {} (handler `{}`, {}): {e}",
                        row.method,
                        row.pattern,
                        row.handler,
                        file.display()
                    )
                })?;
                // 契约键 = (api 文件, handler 链)（v0.1.64）：嵌套组各 verb
                // 契约互不串门；与 run_module_validated 的 check_request 同键。
                reg.insert(file, &row.handler, contract).map_err(|e| {
                    format!("server.schema_validation: cannot register contract: {e}")
                })?;
            }
        }
        let n = reg.len();
        *backend
            .input_contracts()
            .write()
            .unwrap_or_else(|p| p.into_inner()) = reg;
        if n > 0 {
            eprintln!("input contracts: {n} route-method(s) validated before reaching JS");
        }
    }
    Ok(())
}

/// 相位：HTTP 层装配（证书加载/校验门 → MCP/RPC 防线 → svc gate → 路由 timeout
/// → Pipeline → WS 挂载 → 运行时挂载/静态 → app_with_exec + WS 合并）。
#[allow(clippy::too_many_arguments)]
fn build_http_router<MB: Fn() -> Bridge + Send + Sync + Clone + 'static>(
    cfg: &Config,
    config_dir: &Path,
    resolved: Vec<ResolvedMount>,
    tables: Vec<(String, routes::RouteTable)>,
    make_bridge: MB,
    actor: serve::actor::JsActor,
    dispatch_actor: serve::actor::JsActor,
    timeout: Option<Duration>,
    auth: &Option<Arc<dyn only_js::bridge::AuthGuard>>,
    profiles: &ResourceProfiles,
    stable: &Arc<StableState>,
    module_index: Option<&ModuleIndex>,
) -> Result<Router, String> {
    // 证书必配（门禁已确保两路径齐备）→ 加载并校验，证书失效即拒绝启动。
    // 运行中过期由热加载切换到 Grace/Expired → GET 限制（handle 内），服务不中断。
    let (cert_status, cert_valid_until) = load_cert_with_watcher(&cfg, config_dir)?;

    config::validate_tenant_binding(&cfg, auth.is_some())?;
    config::validate_dynamic_blob(&cfg)?;
    // MCP/RPC 装配防线（spec 2026-10-30 R7/R9 + v0.1.110 终审）：enabled 但未
    // 装配 auth 插件且未显式 allow_anonymous → 拒启——否则端点匿名暴露全路由
    // 机器可读目录。两端共用执行链，门控口径一致。
    let mcp_cfg = cfg.server.mcp.clone().unwrap_or_default();
    validate_mcp_gate(&mcp_cfg, "mcp", auth.is_some())?;
    validate_mcp_gate(&cfg.server.rpc, "rpc", auth.is_some())?;
    if !mcp_cfg.enabled {
        let n_routes: usize = tables.iter().map(|(_, t)| t.listing().len()).sum();
        if n_routes > 0 {
            tracing::info!(
                "{n_routes} routes could be exposed via MCP: set server.mcp.enabled=true"
            );
        }
    }
    // R9 scopes 线：SvcGate——svc token 的 jti 吊销面（查 oj_svc_token，30s TTL）。
    // 库选择跟随 db 重定向（oj test 的 --db/db.test）：JS 侧经 db_override 写测试库，
    // 这里若仍读物理 default，jti 门会因查无行 fail-closed（R6 svc-rotation L1 事故）。
    // 无该库时缺位：dispatch 端 jti 门 fail-closed，svc 标记的 token 一律拒；
    // auth 关闭时无 token 可验，不告警。
    let svc_db_key = profiles.db.as_deref().unwrap_or("default");
    // 点查占位符按方言注入（评审 #5）：sqlx::Any 层 postgres 须 `$1`，
    // 其余 `?`（对齐 accessor_sqlx 的方言表）；未知/缺席回落 `?`（sqlite 系）。
    let svc_ph: &'static str = cfg
        .db
        .get(svc_db_key)
        .map(|d| if d.starts_with("postgres") { "$1" } else { "?" })
        .unwrap_or("?");
    let svc_gate = match stable.dbs.get(svc_db_key) {
        Some(acc) => Some(Arc::new(serve::svc_gate::SvcGate::with_placeholder(
            acc.clone(),
            svc_ph,
        ))),
        None => {
            if auth.is_some() {
                tracing::warn!(
                    "svc tokens cannot be verified without a default db — svc-marked tokens will be denied"
                );
            }
            None
        }
    };
    // U-18 批 T1.3：装配期 fail-fast——pattern 悬空（零命中/含 {}）在监听前拒绝，
    // 热更路径复用同一装配，悬空 reload 同样被点名拒绝。
    let route_timeouts: Vec<(String, std::time::Duration)> = cfg
        .server
        .route_timeouts
        .iter()
        .map(|r| {
            if r.pattern.trim().is_empty() {
                return Err("server.route_timeouts: empty pattern".to_string());
            }
            config::parse_duration(&r.timeout)
                .map(|d| (r.pattern.clone(), d))
                .map_err(|e| format!("server.route_timeouts[{}]: {e}", r.pattern))
        })
        .collect::<Result<Vec<_>, String>>()?;
    {
        let route_keys: Vec<String> = tables
            .iter()
            .flat_map(|(_, t)| t.patterns().into_iter().map(str::to_string))
            .collect();
        let pats: Vec<String> = route_timeouts.iter().map(|(p, _)| p.clone()).collect();
        validate_route_timeouts(&pats, &route_keys)?;
    }
    let pipeline = serve::Pipeline {
        tenant_header: cfg.tenant.enable.then(|| cfg.tenant.header_key.clone()),
        tenant_require_signed_claim: cfg.tenant.require_signed_claim,
        tenant_anon: config::anon_paths(&cfg.tenant.anonymous_paths),
        auth_anon: cfg
            .auth
            .as_ref()
            .map(|a| config::anon_paths(&a.anonymous_paths))
            .unwrap_or_default(),
        auth: auth.clone(),
        max_upload: cfg.server.max_upload_bytes,
        blob_upload_max: cfg.server.blob_upload_max_bytes,
        // oj-5c：路由级 timeout 覆盖（解析/校验见上方 T1.3：fail-fast 含悬空 pattern 拒启）。
        route_timeouts,
        // blob default 经 stable.blobs 暴露（stable 单源；拆分前为 blobs.default()）。
        blob: stable.blobs.default(),
        // MCP / 裸 JSON-RPC 端点（R7/R8/R9）：enabled 才挂，白名单 fail-closed。
        mcp: mcp_cfg.enabled.then(|| serve::McpConfig {
            modules: mcp_cfg.modules.clone(),
            allow_anonymous: mcp_cfg.allow_anonymous,
            // R9 scopes 线：destructive 级换签掩码（运营选项，缺省关）。
            act_mask_destructive: mcp_cfg.act_mask_destructive,
            // L1/L2 呈现模式（spec 2026-11-12）：config 镜像枚举 → serve 枚举。
            expose: match mcp_cfg.expose.unwrap_or_default() {
                config::ExposeCfg::Flat => serve::mcp::ExposeMode::Flat,
                config::ExposeCfg::Grouped => serve::mcp::ExposeMode::Grouped,
                config::ExposeCfg::Routed => serve::mcp::ExposeMode::Routed,
            },
            // serverInfo.version 与 `oj --version` 同一来源。
            server_version: env!("CARGO_PKG_VERSION").to_string(),
        }),
        rpc: cfg.server.rpc.enabled,
        act_mask_destructive: mcp_cfg.act_mask_destructive,
    };
    // WS 目录镜像挂载：逐 api 挂载。路径口径与 api.ts **同源**（`ws::ws_mounts`
    // 走 `routes::mirror_rel`）——`--module-root` 下由模块索引给 `{prefix}/{模块根内路径}`，
    // 不再按挂载根平铺（v0.1.87：平铺会让 `src/wiki/api/ws.ts` 挂成 `/api/wiki/api/ws`）。
    let ws_opts = serve::ws::WsOptions {
        max_connections: cfg.ws.max_connections,
        workers_per_route: cfg.ws.workers_per_route,
        idle_linger_ms: cfg.ws.idle_linger_ms,
    };
    let mut ws_router = Router::new();
    // (挂载目录, 挂载)——清单按各自挂载根取相对路径显示。
    let mut ws_mounts: Vec<(PathBuf, ws::WsMount)> = Vec::new();
    for m in resolved.iter().filter(|m| m.kind.api().is_some()) {
        let (prefix, mdir, ts) = match m.kind.api() {
            Some((d, ts)) => (m.prefix.as_str(), d, ts),
            None => unreachable!("filtered above"),
        };
        // 碰撞（两个不同目录的 ws 文件映射到同一 path）→ 拒启：胜者决定执行哪份 JS。
        let mounts = ws::ws_mounts(prefix, mdir, ts, module_index)?;
        ws_router = ws_router.merge(ws::mirror_routes(
            &mounts,
            timeout.unwrap_or(Duration::from_secs(30)),
            make_bridge.clone(),
            ws_opts,
            auth.clone(),
        ));
        ws_mounts.extend(mounts.into_iter().map(|mo| (mdir.to_path_buf(), mo)));
    }
    // 挂载清单（外显）：WS 不进路由表也不进 openapi.json，启动打印是唯一权威面——
    // 下游工具据此核对，不得再从目录结构推 WS 路径。`[anonymous]` = 命中
    // `auth.anonymous_paths`：浏览器 WS 发不了 Authorization 头，匿名是其唯一入口，
    // 命中即「该端点全程匿名可达」（一次验、持续用），故显式点名。
    if !ws_mounts.is_empty() {
        let anon = cfg
            .auth
            .as_ref()
            .map(|a| config::anon_paths(&a.anonymous_paths))
            .unwrap_or_default();
        eprintln!("ws: {} mount(s)", ws_mounts.len());
        for (mdir, mo) in &ws_mounts {
            let rel = mo.file.strip_prefix(mdir).unwrap_or(&mo.file).display();
            let tag = if auth.is_some() {
                if serve::path_matches(&anon, &mo.path_no_base) {
                    " [anonymous]"
                } else {
                    " [guarded]"
                }
            } else {
                ""
            };
            eprintln!("  GET {} → {}{}", mo.path, rel, tag);
        }
    }
    // server.html_meta_handler（v0.1.25）：必须在（某个挂载的）路由表里命中 GET
    // 路由——拼错 fail-fast（静默降级会让「已注入 meta」变成一句只在爬虫侧才暴露
    // 的谎话）。多 api 挂载：按 handler 前缀定表。
    validate_html_meta_handler(&cfg, &tables)?;
    // MCP `oj_` 保留名 fail-fast（spec 2026-11-12 L1/L2 基座）：每个挂载的
    // 净化后 tool 名恰为元工具保留名（oj_search_tools/oj_list_groups）→ 拒启，
    // 报错点名肇事 route。覆盖所有 mount；dev 热重载新增撞名不在此列（已知限制）。
    // 评审 Important 收口：catalog 生成失败的挂载**不扩大爆炸半径**（v0.1.134
    // 前这类部署 REST 照常、仅 /mcp 请求期 -32603）——扫描只升级保留名碰撞。
    // v0.1.135 上游需求收窄（oj-requirement-mcp-reserved-prefix.md §5 A+B）：
    // 前缀判定 → 精确名判定；且先经 modules 白名单裁剪——被排除的模块不参与校验。
    if cfg.server.mcp.as_ref().is_some_and(|m| m.enabled) {
        scan_reserved_tool_names(
            &tables,
            cfg.server.mcp.as_ref().and_then(|m| m.modules.as_ref()),
        )?;
    }
    // server.cors（v0.1.35）：credentials 需显式 origins——否则 tower-http 运行期
    // panic（Any 源 + credentials 不被允许）。装配期 fail-fast 比请求期崩溃更友好。
    if let Some(cors) = &cfg.server.cors
        && cors.credentials
        && cors.origins.is_empty()
    {
        return Err(
                "server.cors: credentials=true 需要显式 origins（origins 为空 = 允许任意源，不可与 credentials 同用）"
                    .into(),
            );
    }
    // 运行时挂载：api 条目吸收同 prefix 的 web（配对 → 无 spa）；独立 web 原样。
    // 最长前缀排序归 serve::app()。
    let runtime_mounts = build_runtime_mounts(resolved, tables);
    // server.static（v0.1.116 OJ-9/10）：默认行为变更的启动声明（spec D12——
    // 多站点排障可归因，关闭键名随行）。
    let (static_layer, web_cache_policy) = static_opts_of(&cfg.server.static_conf, config_dir)?;
    if static_layer.is_some()
        && runtime_mounts
            .iter()
            .any(|m| matches!(m, serve::RuntimeMount::Web(_)))
    {
        let sc = &cfg.server.static_conf;
        eprintln!(
            "serve: static compression on (br q{}, gzip L{}, cache {}) / web cache policy {} \
                 — off keys: server.static.compression, server.static.web_cache_policy",
            sc.brotli_quality,
            sc.gzip_level,
            static_layer
                .as_ref()
                .and_then(|l| l.cache_dir.as_deref())
                .map(|d| d.display().to_string())
                .unwrap_or_else(|| "off".into()),
            sc.web_cache_policy,
        );
    }
    let router = serve::app_with_exec(
        runtime_mounts,
        actor,
        timeout,
        // 静态增强（v0.1.25）：per-route meta 注入（静态 JSON 打底 + 动态 handler
        // 覆盖）+ HTML Cache-Control；SPA 回落已下沉挂载 `spa`。
        serve::StaticOpts {
            html_meta: cfg.server.html_meta.clone(),
            html_meta_handler: cfg.server.html_meta_handler.clone(),
            html_cache_control: cfg.server.html_cache_control.clone(),
            // REQ-G（v0.1.148）：站点级 CSP meta 改写。
            csp: cfg.server.content_security_policy.clone(),
            // oj-8：全局自定义响应头（per-site 覆盖在 WebMount.headers）。
            response_headers: cfg
                .server
                .response_headers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            // server.static（v0.1.116 OJ-9/10）：压缩选项与默认缓存策略。
            static_layer,
            web_cache_policy,
        },
        pipeline,
        cert_status,
        cert_valid_until,
        // 插件自省清单经 stable 单源读取（与 StableState.plugins 同源）。
        Arc::new(stable.plugins.clone()),
        // REQ-11 G2：挂断联动登记表（与 StableState.exec_sessions 同一 Arc）。
        Some(stable.exec_sessions.clone()),
        // R9 scopes 线：jti 吊销门（fail-closed 缺位即拒 svc 标记 token）。
        svc_gate,
        // bridge.call 内部分发（v0.1.131）：app_with_exec 装配 hook 进共享槽
        // （槽 = StableState.dispatch，与全部 Bridge 的 Extras 同一 Arc）。
        Some((dispatch_actor, stable.dispatch.clone())),
        cfg.server.cors.clone(),
    )
    .merge(ws_router);
    Ok(router)
}

impl App {
    /// 取走影子装配产物（v0.1.122 D3）：仅复用路径 Some；取后不复（take 语义）。
    pub fn take_pending_assembly(&mut self) -> Option<PerGenAssembly> {
        self.pending_assembly.take()
    }

    /// 进程内 dispatch：克隆 router + oneshot（零 TCP）。外层 timeout 防 hang（修正 #10）。
    pub async fn dispatch(&self, req: Request<Body>) -> axum::http::Response<Body> {
        let router = self.router.clone();
        match tokio::time::timeout(DISPATCH_TIMEOUT, router.oneshot(req)).await {
            Ok(resp) => resp.expect("oneshot dispatch is infallible"),
            Err(_) => {
                // 超时：返回 408 信封。
                let mut r = axum::http::Response::new(Body::from(
                    only_js::bridge::fail(408, "dispatch timed out", &serde_json::Value::Null).0,
                ));
                *r.status_mut() = StatusCode::REQUEST_TIMEOUT;
                r
            }
        }
    }

    /// 绑定并服务（行为同原 `start`：`.merge(ws)` 已在 from_config 完成；port-0 随机端口）。
    /// `&self`（不消费 App）：停机路径还要用它做 `drain_mail`（在途邮件排空）。
    pub async fn serve(&self, addr: SocketAddr) -> Result<(SocketAddr, JoinHandle<()>), String> {
        self.serve_graceful(addr, std::future::pending()).await
    }

    /// 绑定并服务 + 优雅停机（spec §6 ⑤）：`shutdown` resolve 后停止接受新连接、
    /// 排空在途请求（与任务池停机同一信号触发）。`&self`：调用方在服务停止后仍需
    /// 用它做停机排空（`drain_mail`）。
    pub async fn serve_graceful(
        &self,
        addr: SocketAddr,
        shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> Result<(SocketAddr, JoinHandle<()>), String> {
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(|e| format!("bind: {e}"))?;
        self.serve_graceful_on(listener, shutdown).await
    }

    /// 监督者模式（v0.2.0）：复用父进程继承的 listener，不再重复 bind。
    pub async fn serve_graceful_on(
        &self,
        listener: tokio::net::TcpListener,
        shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> Result<(SocketAddr, JoinHandle<()>), String> {
        let bound = listener
            .local_addr()
            .map_err(|e| format!("local_addr: {e}"))?;
        let router = self.router.clone(); // Router 克隆廉价（内部 Arc）
        let h = tokio::spawn(async move {
            let _ = serve::serve_router(listener, router, shutdown).await;
        });
        Ok((bound, h))
    }

    /// 热更新服务形态（v1，仅 `server.reload_api=true` 时由 `serve_cmd::run` 调用）：
    /// listener 永生 + 外层单一 fallback（`ReloadState` 持有当前内层 Router 的 watch 通道）。
    /// `rs` 已由 `serve_cmd` 构造（含 `reload_executor` 闭包与首代内层 Router）。
    pub async fn serve_hot_reload(
        &self,
        addr: SocketAddr,
        rs: std::sync::Arc<serve::reload::ReloadState>,
        shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> Result<(SocketAddr, JoinHandle<()>), String> {
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(|e| format!("bind: {e}"))?;
        self.serve_hot_reload_on(listener, rs, shutdown).await
    }

    /// 监督者模式（v0.2.0）：复用父进程继承的 listener 启动可热更服务。
    pub async fn serve_hot_reload_on(
        &self,
        listener: tokio::net::TcpListener,
        rs: std::sync::Arc<serve::reload::ReloadState>,
        shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> Result<(SocketAddr, JoinHandle<()>), String> {
        let bound = listener
            .local_addr()
            .map_err(|e| format!("local_addr: {e}"))?;
        let h = tokio::spawn(async move {
            let _ = serve::reload::serve_swappable(listener, rs, shutdown).await;
        });
        Ok((bound, h))
    }

    /// 长任务停机 flag（serve_cmd 信号处理器置位）。
    pub fn tasks_flag(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.tasks_flag.clone()
    }

    /// 合并附加路由（PRD v2 任务管理 API：装配在 from_config 之后，经此挂进主 router）。
    pub fn merge_router(&mut self, r: Router) {
        self.router = self.router.clone().merge(r);
    }

    /// 任务管理 API 装配状态（serve_cmd 组装 `{base}/tasks` 路由用）。
    pub fn tasks_api_state(
        &self,
        registry: Arc<only_js::bridge::task_pool::TaskRegistry>,
        pool: Option<Arc<only_js::bridge::task_pool::TaskPool>>,
    ) -> serve::tasks::TasksApiState {
        serve::tasks::TasksApiState {
            registry,
            pool,
            auth: self.auth_guard.clone(),
            tenant_header: self.tenant_header.clone(),
            tenant_anon: self.tenant_anon.clone(),
        }
    }

    /// 停机排空在途邮件（spec §6 ⑤「停机 graceful drain」）：SIGTERM/正常退出的停机路径调用
    /// （HTTP 停收 + 任务收场**之后**，进程退出之前）。
    ///
    /// 控制报文 drain 是**同步**语义（会等至多 `timeout`）⇒ 放 blocking 池，不占 reactor 线程。
    /// 失败只告警不阻断：停机路径的目标是「尽力送达」，不是「保证送达」。
    pub async fn drain_mail(&self, timeout: Duration) {
        let Some(mail) = self.stable.mail.clone() else {
            return; // 未配 smtp / 未装 oj-mail：无可排空
        };
        match tokio::task::spawn_blocking(move || drain_mail_backend(&mail, timeout)).await {
            Ok(v) if v["code"] == 0 && v["data"]["drained"] == true => {
                eprintln!("mail: drain ok（在途投递已排空）");
            }
            Ok(v) => {
                // 超时或后端不支持：如实告警（超时 ⇒ 在途邮件可能被丢弃）。
                eprintln!(
                    "warn: mail drain 未完成：{}（在途邮件可能被丢弃）",
                    v["msg"].as_str().unwrap_or("未知原因")
                );
            }
            Err(e) => eprintln!("warn: mail drain 任务异常：{e}"),
        }
    }

    /// 任务 Bridge 工厂（tasks_flag 已注入；监督器每任务一条线程独立建桥）。
    pub fn make_task_bridge(&self) -> Arc<dyn Fn() -> Bridge + Send + Sync> {
        self.make_task_bridge.clone()
    }

    /// 唯一 StableState（与 actor 共享后端），供测试运行时构造 bridge_ext。
    pub fn stable(&self) -> Arc<StableState> {
        self.stable.clone()
    }

    /// 后端装配产物（含全部连接池 + 插件 vtable）；热更时复用以避免重连（§5 ②）。
    pub fn backend(&self) -> Arc<Backend> {
        self.backend.clone()
    }

    /// 当前鉴权守卫（reload 注入 `ReloadState` 用；返回克隆的 `Arc` 句柄）。
    pub fn auth_guard(&self) -> Option<Arc<dyn only_js::bridge::AuthGuard>> {
        self.auth_guard.clone()
    }

    /// API 基础前缀。
    pub fn base(&self) -> &str {
        &self.base
    }

    /// 路由表副本（client.ws 惰性本地 `axum::serve` 用；oneshot 派发覆盖不到 WS 帧循环）。
    pub fn router(&self) -> Router {
        self.router.clone()
    }
}
