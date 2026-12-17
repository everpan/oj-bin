#![allow(clippy::needless_borrow)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use oj_plugin_ffi;
use only_js::bridge::blob::BlobRegistry;
use only_js::bridge::ldap::{FfiLdapBackend, LdapBackend, LdapConfig};
use only_js::bridge::mail::{FfiMailBackend, MailBackend, MailConfig};
use only_js::bridge::mq::MqInstance;
use only_js::bridge::plugin_loader::kv_backend_connect;
use only_js::bridge::{AssemblySlot, EventBroker, PerGenAssembly, SqlGuard, StableState};
use only_js::bridge::{
    Bridge, EsBackend, Extras, InMemoryKV, JwtCfg, KVStore, LoaderShared, ModuleCtx, ModuleIndex,
    NamedRegistry, SchemaRegistry,
};
use only_js::config::Config;
use only_js::contract::InputContractRegistry;
use serve::routes;

use crate::manifest;
use crate::serve_cmd::{Registries, assemble_blobs, assemble_plugins, connect_dbs};

use super::gates::*;
use super::mounts::*;
use super::{Backend, ResourceProfiles};

/// 探测 `<dir>/ext_boot.js`：不存在 → None（静默）；存在但 stat/canonicalize 失败 → Err（fail-fast）。
/// 命中时冻结 `?v=<mtime>` 并打印绝对路径 —— 改动后须重启进程，这行日志是唯一的核对依据。
pub fn ext_boot_spec(dir: &Path) -> Result<Option<String>, String> {
    let p = dir.join("ext_boot.js");
    if !p.is_file() {
        return Ok(None);
    }
    let spec = only_js::bridge::versioned_specifier(&p).map_err(|e| format!("ext_boot.js: {e}"))?;
    eprintln!("ext_boot: loaded {} ({spec})", p.display());
    Ok(Some(spec.to_string()))
}

/// 启动期预热 boot：建一个 runtime 跑完 ext_boot，失败即 `Err`。
/// 与 `routes::bridge_introspector` 同构（独立线程 + current_thread runtime）——`Bridge`
/// 是 `!Send`，而 `App::from_config` 跑在 multi_thread 主 runtime 上（future 须 Send），
/// 不可在其中直接 await bridge。
pub(crate) fn prewarm_boot(
    make_bridge: impl Fn() -> Bridge + Send + Sync + 'static,
) -> Result<(), String> {
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("prewarm runtime");
        let b = make_bridge();
        rt.block_on(async { b.prewarm().await })
            .map_err(|e| format!("ext_boot: {e}"))
    })
    .join()
    .unwrap_or_else(|_| Err("ext_boot: prewarm thread panicked".to_string()))
    .map_err(|e| format!("{e} (edit ext_boot.js, then restart the process)"))
}

/// KV（装配第 6 步）：声明了 `redis.<key>` → 经 kv 插件 vtable connect（单例 fail-fast）；
/// 未声明 → 内置 `InMemoryKV` 兜底。`key` 来自 `--redis`（默认 "default"）。
pub(crate) async fn connect_kv(
    cfg: &Config,
    registries: &Registries,
    key: &str,
) -> Result<Arc<dyn KVStore>, String> {
    match cfg.redis.get(key) {
        Some(url) => match registries.kv {
            Some(vt) => kv_backend_connect(vt, url)
                .await
                .map_err(|e| format!("redis '{key}': {e}")),
            None => Err("config declares redis but no kv plugin loaded \
                 (run `cargo xtask plugin kv-redis`)"
                .to_string()),
        },
        None => {
            if cfg.redis.is_empty() {
                Ok(Arc::new(InMemoryKV::new()) as Arc<dyn KVStore>)
            } else {
                let mut names: Vec<&str> = cfg.redis.keys().map(|s| s.as_str()).collect();
                names.sort_unstable();
                Err(format!(
                    "--redis profile '{key}' not declared (available redis profiles: {names:?})"
                ))
            }
        }
    }
}

/// mq 插件名 → 服务的 kind（strip "bus-"；历史插件名 rabbitmq 归一为 rabbit，评审 F7）。
pub(crate) fn mq_kind_of(desc_name: &str) -> Option<&'static str> {
    match desc_name.strip_prefix("bus-")? {
        "kafka" => Some("kafka"),
        "rabbitmq" | "rabbit" => Some("rabbit"),
        _ => None,
    }
}

/// mq 命名实例装配（spec §3/§7）：kafkas:/rabbits: 段逐实例 connect（kind 注入 cfg）→
/// MqInstance。段缺省 = 空 registry（JS 侧 undefined）。失败 fail-fast：
/// 段声明但无对应 kind 插件 / 插件拒绝 cfg（kind 不符、参数缺失）/ 注册重名。
pub(crate) async fn build_mq_registries(
    cfg: &Config,
    mq: &[(String, &'static oj_plugin_ffi::MqVtable)],
    kafka_profile: Option<&str>,
    rabbit_profile: Option<&str>,
) -> Result<
    (
        Arc<NamedRegistry<MqInstance>>,
        Arc<NamedRegistry<MqInstance>>,
    ),
    String,
> {
    const BACKOFF: Duration = Duration::from_millis(10);
    let mut kinds: Vec<&'static str> = Vec::new();
    for (name, _) in mq {
        if let Some(k) = mq_kind_of(name) {
            if kinds.contains(&k) {
                return Err(format!(
                    "plugins conflict: multiple mq plugins serve kind '{k}' ({name})"
                ));
            }
            kinds.push(k);
        }
    }
    let mut kafkas = NamedRegistry::new();
    let mut rabbits = NamedRegistry::new();
    for (section, key, kind, reg, profile) in [
        (&cfg.kafkas, "kafkas", "kafka", &mut kafkas, kafka_profile),
        (
            &cfg.rabbits,
            "rabbits",
            "rabbit",
            &mut rabbits,
            rabbit_profile,
        ),
    ] {
        if section.is_empty() {
            continue;
        }
        let vt = mq
            .iter()
            .find_map(|(n, vt)| (mq_kind_of(n) == Some(kind)).then_some(*vt))
            .ok_or_else(|| format!("config declares {key} but no mq plugin for kind '{kind}'"))?;
        for (name, v) in section {
            let mut obj = v.clone();
            if let Some(o) = obj.as_object_mut() {
                o.insert("kind".into(), serde_json::Value::String(kind.into()));
            }
            let inst = MqInstance::ffi_connect(kind, vt, obj.to_string(), BACKOFF)
                .await
                .map_err(|e| format!("{key}.{name}: {e}"))?;
            reg.register(name, Arc::new(inst))
                .map_err(|e| format!("mq register: {e}"))?;
        }
        // `--kafka`/`--rabbit`：把选中 profile 别名为 "default"（字面 kafka("default") 即选中源）。
        if let Some(p) = profile {
            reg.set_default_alias(p).map_err(|e| e.to_string())?;
        }
    }
    Ok((Arc::new(kafkas), Arc::new(rabbits)))
}

/// 归属图 + SchemaRegistry 复活（§4.8，装配第 11 步；v0.1.58 多挂载）：逐 api 树
/// discover 全模块 → schema.yaml + manifest(db/deps) → registry（S002 同表双声明
/// fail-fast，含跨树；table_owned 记 owner）+ ModuleCtx map（键 = 模块目录绝对路径，
/// run_module 祖先命中注入）。**模块名跨树重复 → 报错**（旧单树形态下
/// `module_map.insert` 会静默共存，多挂载下同名模块的路由归属会变得不可判读）。
/// reconcile 不在此执行——由 server 装配层在迁移 gate 后显式调用
/// `schema::reconcile_all`（spec §2.2 #12）。
pub(crate) async fn build_schema_and_modules(
    trees: &[(PathBuf, bool)],
    guard: SqlGuard,
    shared_allow: &[String],
    module_index: Option<&ModuleIndex>,
) -> Result<
    (
        SchemaRegistry,
        Arc<std::collections::HashMap<String, ModuleCtx>>,
    ),
    String,
> {
    let mut registry = SchemaRegistry::new();
    let mut module_map: std::collections::HashMap<String, ModuleCtx> =
        std::collections::HashMap::new();
    let mut module_owner: std::collections::HashMap<String, PathBuf> =
        std::collections::HashMap::new();
    for (dir, ts) in trees {
        for (name, mdir) in manifest::discover(dir, *ts, module_index)? {
            if let Some(prev) = module_owner.get(&name) {
                return Err(format!(
                    "module {name:?} declared in multiple places ({} and {}) — module names must be unique across api mounts",
                    prev.display(),
                    mdir.display()
                ));
            }
            module_owner.insert(name.clone(), mdir.clone());
            let mf = manifest::parse_one(&mdir.join("manifest.yaml"))?;
            if let Some(f) = crate::schema::SchemaFile::load(&mdir)? {
                if guard != SqlGuard::Off {
                    f.validate_tenant(&name)?;
                    for st in f.shared_tables() {
                        if !shared_allow.iter().any(|a| a == st) {
                            eprintln!(
                                "warn: [{name}] 共享表声明 {st:?} 未列入 tenant.shared_allow，按受租户约束处理（tenant_id 列校验将生效）"
                            );
                        }
                    }
                }
                // 列类型未识别 → 拒载并点名（不再静默当 text；见 SchemaFile::registry_tables）。
                for (t, pk, cols, tenant_flag) in
                    f.registry_tables().map_err(|e| format!("[{name}] {e}"))?
                {
                    if registry.has_table(t) {
                        return Err(format!(
                            "S002: 表 {t:?} 被多个模块声明（{} 与 {name}）",
                            registry.owner_of(t).unwrap_or("?")
                        ));
                    }
                    // 共享表 = 显式 tenant:false 且列于 shared_allow 白名单（交集，fail-closed）。
                    let shared = !tenant_flag && shared_allow.iter().any(|a| a == t);
                    // v0.1.24：带列类型装配（租户守卫按 tenant_id 列类型绑定数值/字符串）。
                    registry = registry.table_owned_shared_typed(&name, t, &pk, &cols, shared);
                }
            }
            module_map.insert(
                mdir.to_string_lossy().into_owned(),
                ModuleCtx {
                    name: name.clone(),
                    // http.module.version 数据源：dev = src/<m>/manifest.yaml；
                    // release = dist/<m>-<v>/manifest.yaml（build 时原样拷贝）。
                    version: mf.version.clone(),
                    deps: Arc::new(mf.deps.keys().cloned().collect()),
                    db: mf.db.clone(),
                },
            );
        }
    }
    Ok((registry, Arc::new(module_map)))
}

/// jwt / oidc 原语配置（auth 与 OIDC 解耦后注入 bridge Extras 的两项）。
type JwtOidcCfg = (
    Option<Arc<JwtCfg>>,
    Option<Arc<only_js::bridge::oidc::OidcState>>,
);

/// platform 段装配产物（grants 对；`platform:` 缺省 = (None, None) 全 deny）。
type PlatformGrants = (
    Option<Arc<only_js::bridge::platform::PlatformGrant>>,
    Option<Arc<only_js::bridge::platform::ExecGrant>>,
);

/// platform 段装配（ojm 批次，设计稿 §1.2「抢注防护与受控挂载」）：
/// ① **受控挂载根**（特权名单非空时必配）：`platform.root` 须作为 api mount 接入
///    装配（模块归属/路由只能来自挂载树 discover，目录祖先命中机制不变）；其
///    discover 产物名 P 豁免抢注检查，且 `modules` ⊆ P（悬空特权 fail-fast）。
/// ② **抢注防护**（fail-fast）：特权名出现在市场安装树（api 挂载树 discover 产物）
///    且不在 P 中 → Err 点名——「安装名为 X 的 bundle = 继承 X 特权」被装配校验阻断；
///    同名同时出现在受控根与另一挂载树由 build_schema_and_modules 的跨树唯一性
///    检查先行拦截。特权模块只能由部署方放入 `platform.root`。
/// ③ grants 构建：[`PlatformGrant`]（canonical trusted 集合，fs.root 自动并入，
///    trusted_paths 相对 config_dir 解析、不存在 fail-fast）与 [`ExecGrant`]
///    （argv 模板原样保存，阶段 3 解析匹配）。`platform:` 缺省 = (None, None) 全 deny。
pub(crate) fn build_platform_grants(
    cfg: &Config,
    config_dir: &Path,
    fs_grant: &Option<Arc<only_js::bridge::fs::FsGrant>>,
    trees: &[(PathBuf, bool)],
    installed: &std::collections::HashSet<String>,
    module_index: Option<&ModuleIndex>,
) -> Result<PlatformGrants, String> {
    let Some(p) = &cfg.platform else {
        return Ok((None, None));
    };
    // 受控挂载根校验（特权名单非空时）：root 必配 + 必须已挂载为 api mount +
    // discover 产物名集合 P。
    let p_names: Option<std::collections::HashSet<String>> = if p.modules.is_empty() {
        None
    } else {
        let Some(root_cfg) = p.root.as_deref() else {
            return Err("platform.modules is set but platform.root is missing — \
                 privileged modules need a controlled mount root"
                .into());
        };
        let raw = Path::new(root_cfg);
        let proot = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            config_dir.join(raw)
        };
        let proot = proot.canonicalize().map_err(|e| {
            format!(
                "platform.root canonicalize failed ({}): {e}",
                proot.display()
            )
        })?;
        // 互斥校验：受控根与任何**其它** api 挂载树不得同径或互为父子（前缀关系）——
        // 防部署方误把受控根指到市场安装树（含父目录形态：受控根本身并非挂载树，
        // 其子树里的市场产物会静默穿透抢注绊线）。同径重复树由跨树唯一性检查拦截。
        for (t, _) in trees {
            if *t == proot {
                continue;
            }
            if t.starts_with(&proot) || proot.starts_with(t) {
                return Err(format!(
                    "platform.root ({}) must not overlap another api mount ({}) — \
                     the anti-squatting tripwire would be silently disabled",
                    proot.display(),
                    t.display()
                ));
            }
        }
        let (troot, tts) = trees.iter().find(|(r, _)| *r == proot).ok_or_else(|| {
            format!(
                "platform.root ({}) must be mounted as an api mount \
                 to give platform modules routes and ownership",
                proot.display()
            )
        })?;
        Some(
            crate::manifest::discover(troot, *tts, module_index)?
                .into_iter()
                .map(|(n, _)| n)
                .collect(),
        )
    };
    for name in &p.modules {
        // 抢注（豁免受控根产物 P）：特权名出现在市场安装树且不在受控根下 → fail-fast。
        if installed.contains(name) && !p_names.as_ref().is_some_and(|s| s.contains(name)) {
            return Err(format!(
                "platform module '{name}' must not come from an install tree \
                 (deploy it in a platform-controlled directory under platform.root)"
            ));
        }
    }
    if let Some(p_names) = &p_names {
        for name in &p.modules {
            if !p_names.contains(name) {
                return Err(format!(
                    "platform module '{name}' is not deployed under platform.root \
                     (dangling privilege: no module implementation)"
                ));
            }
        }
    }
    // trusted_paths 相对 config_dir 解析（对齐 fs.root 的 static_dir 同形）；
    // canonicalize + 不存在 fail-fast 归 platform.rs 单点。
    let trusted_raw: Vec<PathBuf> = p
        .trusted_paths
        .iter()
        .map(|tp| {
            let pp = Path::new(tp);
            if pp.is_absolute() {
                pp.to_path_buf()
            } else {
                config_dir.join(pp)
            }
        })
        .collect();
    let fs_root = fs_grant.as_ref().map(|g| g.root.clone());
    let platform = Arc::new(only_js::bridge::platform::PlatformGrant::new(
        p.modules.clone(),
        &trusted_raw,
        fs_root.as_deref(),
    )?);
    let exec = Arc::new(only_js::bridge::platform::ExecGrant::new(
        p.exec
            .iter()
            .map(|(m, c)| (m.clone(), (c.allow.clone(), c.env.clone())))
            .collect(),
    ));
    Ok((Some(platform), Some(exec)))
}

/// 热装抢注拦截（v0.1.122 D3，语义对齐 [`build_platform_grants`] 的装配期绊线）：
/// 复用路径新代**新增**的模块名若命中特权名单 → Err 点名——「热装名为 X 的 bundle
/// = 继承 X 特权」必须被阻断；特权模块只能由部署方放入 `platform.root` 后重启。
/// 增量语义：旧代已有的特权名（受控根产物）豁免——否则每次 reload 都会误伤。
/// 平台未配置（无特权名单）→ 恒放行。
pub(crate) fn check_platform_squatting(
    stable: &StableState,
    asm: &PerGenAssembly,
) -> Result<(), String> {
    let Some(p) = &stable.platform else {
        return Ok(());
    };
    let old = stable.assembly_snapshot();
    for ctx in asm.modules.values() {
        if p.modules.contains(&ctx.name) && !old.modules.values().any(|m| m.name == ctx.name) {
            return Err(format!(
                "platform module '{}' must not be hot-installed \
                 (deploy it in a platform-controlled directory under platform.root, then restart)",
                ctx.name
            ));
        }
    }
    Ok(())
}

/// release 路由构建的空锁门（v0.1.122 D3 / D7 决策）：冷启动空锁 = 忘跑
/// `oj build`，fail-fast；热更复用路径空锁 = 合法「卸载全部模块」，放行。
pub(crate) fn release_route_lock_check(
    lock: &std::collections::BTreeMap<String, String>,
    reused: bool,
) -> Result<(), String> {
    if lock.is_empty() && !reused {
        return Err("manifests.yaml missing or empty — run `oj build` first".into());
    }
    Ok(())
}

/// jwt / oidc 原语配置（装配第 14 步）。auth 与 OIDC 解耦：核心只留原语，端点在 JS；
/// 装配期构造失败即 fail-fast。
pub(crate) fn build_jwt_and_oidc(cfg: &Config, config_dir: &Path) -> Result<JwtOidcCfg, String> {
    let jwt = cfg
        .auth
        .as_ref()
        .map(only_js::bridge::JwtCfg::from_auth_cfg)
        .transpose()
        .map_err(|e| format!("auth: {e}"))?
        .map(Arc::new);
    let oidc = match &cfg.oidc {
        Some(s) => Some(Arc::new(
            only_js::bridge::oidc::OidcState::from_section(s, config_dir)
                .map_err(|e| format!("oidc: {e}"))?,
        )),
        None => None,
    };
    Ok((jwt, oidc))
}

/// http_sso 段 → bridge `Extras.sso`（v0.1.61）。段不存在 = None（JS 报 not configured）。
pub(crate) fn build_sso(cfg: &Config) -> Option<Arc<serde_json::Value>> {
    cfg.http_sso
        .as_ref()
        .map(|m| Arc::new(serde_json::to_value(m).expect("http_sso serialize")))
}

/// mail 装配（装配第 N 步，spec 2026-09-15 §4）：顶层 `smtp:` 段 + oj-mail 插件 vtable
/// → `Arc<dyn MailBackend>`（注入 `Extras.mail` 与 `StableState.mail`，两者同源）。
///
/// **一段两用、同源**：给插件的 cfg 与宿主校验面取自 `plugin_cfg(cfg, "mail")`
/// **同一份 JSON**（`plugins.mail` 透传优先，其次顶层 `smtp:` 段）。宿主只吸收
/// `allowed_from`/`allowed_recipients`（`MailConfig::from_value`），凭据不落宿主。
/// 该 JSON 的形态错误（如 `allowed_from` 写了数字）在**装配期** fail-fast，
/// 不静默退化成「无白名单 → 全部拒绝」。
///
/// `bus` 必须与 `Extras.bus` 同一实例：插件经 `deliver("mail.result")` 上送的结果
/// 由宿主路由存下并扇出给同总线的 JS 订阅者。
///
/// 未配 `smtp:`（cfg 为空）或插件未加载 → `None`：`mail.*` 调用报
/// "mail not configured"（与 es/auth 的「未配置」语义一致）。
pub fn build_mail_backend(
    cfg: &Config,
    top: &serde_json::Value,
    vtable: Option<&'static oj_plugin_ffi::MailVtable>,
    bus: Arc<dyn EventBroker>,
) -> Result<Option<Arc<dyn MailBackend>>, String> {
    // 插件未加载（Registrations.mail 为空）→ 无投递能力，不挂后端。
    let Some(vtable) = vtable else {
        return Ok(None);
    };
    // A5：双配置源（非空 `smtp:` ＋ 非空 `plugins.mail`）此处即 fail-fast ——
    // `plugin_cfg` 会让透传静默胜出，不能等到「改了白名单不生效」才发现。
    crate::serve_cmd::check_mail_cfg_sources(cfg)?;
    let json = crate::serve_cmd::plugin_cfg(cfg, top, "mail", None, None).unwrap();
    let value: serde_json::Value =
        serde_json::from_str(&json).map_err(|e| format!("smtp cfg: {e}"))?;
    // 空 cfg（既无 `smtp:` 段也无 `plugins.mail` 透传）→ 视作未配置。
    if value.as_object().is_none_or(|o| o.is_empty()) {
        return Ok(None);
    }
    let mail_cfg = MailConfig::from_value(&value).map_err(|e| format!("smtp: {e}"))?;
    Ok(Some(Arc::new(FfiMailBackend::new(vtable, mail_cfg, bus))))
}

/// ldap 装配：顶层 `ldap:` 段 + oj-ldap 插件 vtable → `Arc<dyn LdapBackend>`。
///
/// 与 mail 同形：给插件的 cfg 与宿主校验面取自 `plugin_cfg(cfg, "ldap")` 同一份 JSON；
/// 实例字段的白名单由 `LdapConfig::from_value` 裁决（未知键装配期 fail-fast）。
/// 未配 `ldap:`（段缺省/空）或插件未加载 → `None`：`ldap.*` 报 "ldap not configured"。
pub fn build_ldap_backend(
    cfg: &Config,
    top: &serde_json::Value,
    vtable: Option<&'static oj_plugin_ffi::LdapVtable>,
) -> Result<Option<Arc<dyn LdapBackend>>, String> {
    let Some(vtable) = vtable else {
        return Ok(None);
    };
    crate::serve_cmd::check_ldap_cfg_sources(cfg)?;
    let json = crate::serve_cmd::plugin_cfg(cfg, top, "ldap", None, None).unwrap();
    let value: serde_json::Value =
        serde_json::from_str(&json).map_err(|e| format!("ldap cfg: {e}"))?;
    if value.as_object().is_none_or(|o| o.is_empty()) {
        return Ok(None);
    }
    let ldap_cfg = LdapConfig::from_value(&value).map_err(|e| format!("ldap: {e}"))?;
    Ok(Some(Arc::new(FfiLdapBackend::new(vtable, ldap_cfg))))
}

/// 停机排空的**逻辑**（[`App::drain_mail`] 的唯一实现；独立成函数便于单测）：
/// 经 `MailBackend::drain`（控制报文）让插件停收新投递、等在途 job 跑完再销毁 transport。
///
/// 返回统一信封：`code:0`（`data.drained` 标记是否真排空）/ `code:1`（超时，在途可能被丢弃）；
/// 后端调用失败也收敛为 `code:1` 信封（停机路径只告警，不阻断进程退出）。
pub fn drain_mail_backend(mail: &Arc<dyn MailBackend>, timeout: Duration) -> serde_json::Value {
    match mail.drain(timeout) {
        Ok(v) => v,
        Err(e) => serde_json::json!({
            "code": 1, "msg": format!("mail: drain 调用失败（{e}）"), "data": {"drained": false},
        }),
    }
}

/// 装配期挂载 → 运行时挂载：api 条目配各自的表 + dev 兜底，并**吸收**同 prefix 的
/// web（配对 web 无 spa——规则 2 已在 config 层拒绝 `spa: true` + api 同 prefix）；
/// 未被吸收的 web 条目原样成独立挂载。声明序保留（primary = 第一条 api）。
pub(crate) fn build_runtime_mounts(
    resolved: Vec<ResolvedMount>,
    tables: Vec<(String, routes::RouteTable)>,
) -> Vec<serve::RuntimeMount> {
    let mut out = Vec::new();
    let mut paired: std::collections::HashSet<String> = Default::default();
    for m in &resolved {
        if let Some((dir, ts)) = m.kind.api() {
            let table = tables
                .iter()
                .find(|(p, _)| *p == m.prefix)
                .map(|(_, t)| t.clone())
                .unwrap_or_default();
            let web = resolved.iter().find_map(|w| match &w.kind {
                ResolvedMountKind::Web { root, headers, .. }
                    if w.prefix == m.prefix && !paired.contains(&w.prefix) =>
                {
                    paired.insert(w.prefix.clone());
                    Some(serve::WebMount {
                        prefix: w.prefix.clone(),
                        root: root.clone(),
                        headers: headers.clone(),
                        spa: false,
                    })
                }
                _ => None,
            });
            out.push(serve::RuntimeMount::Api {
                prefix: m.prefix.clone(),
                table,
                fallback: ts.then(|| routes::Routes::new(&m.prefix, dir, ts)),
                web,
            });
        }
    }
    for m in &resolved {
        if let ResolvedMountKind::Web { root, headers, spa } = &m.kind
            && !paired.contains(&m.prefix)
        {
            paired.insert(m.prefix.clone());
            out.push(serve::RuntimeMount::Web(serve::WebMount {
                prefix: m.prefix.clone(),
                root: root.clone(),
                headers: headers.clone(),
                spa: *spa,
            }));
        }
    }
    out
}

/// chrome plane 进程级单例槽（REQ-U7a v0.1.153 P4）：Mutex<Option<Weak>> 解环——
/// 跨装配共享同一 manager（热更换代 upgrade 复用，profile/会话跨代存活）。
/// **单装配约束逐条**（P1a 教训）：① 槽读 upgrade 命中 = 复用（不重建）；② 旧
/// manager 已亡（Weak 悬垂）= 槽位**显式换代**——不用 OnceLock（work_slot 同款），
/// 因其二次 set 被静默丢弃，悬垂 Weak 永占槽位、此后每次装配都各自新建（同进程
/// 多 manager，chrome_config_wiring_singleton 全量并发下即翻车）；③ manager 持有的
/// 配置以「槽内 manager 建成时」为准——`chrome:` 段热更变更不生效（须重启进程）。
pub(crate) fn chrome_singleton(
    cfg: &only_js::bridge::cdp::ChromeCfg,
    root: &Path,
) -> Arc<only_js::bridge::cdp::ChromeManager> {
    static SLOT: std::sync::Mutex<Option<std::sync::Weak<only_js::bridge::cdp::ChromeManager>>> =
        std::sync::Mutex::new(None);
    let mut slot = SLOT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(m) = slot.as_ref().and_then(std::sync::Weak::upgrade) {
        return m;
    }
    // profile 根跨进程清扫（构造路径上一次执行，best-effort 静默）：`.oj-chrome` 下
    // 兄弟 p<pid> 目录 kill 探活后清无主者——重启换 pid 不再净增整棵 profile 目录。
    if let Some(chrome_dir) = root.parent() {
        only_js::bridge::cdp::sweep_stale_profile_roots(chrome_dir, std::process::id());
    }
    let mgr = only_js::bridge::cdp::ChromeManager::new(cfg.clone(), root.to_path_buf());
    *slot = Some(Arc::downgrade(&mgr));
    mgr
}

#[allow(clippy::too_many_arguments)]
pub async fn assemble_backend(
    cfg: &Config,
    top: &serde_json::Value,
    config_dir: &Path,
    // api 树集合（v0.1.58 多挂载）：(目录, ts) 逐树 discover；loader 全局 ts 由
    // 调用方取 primary 树的判定传入。
    trees: &[(PathBuf, bool)],
    base: &str,
    ts: bool,
    profiles: &ResourceProfiles,
    // 热更触发槽（ojm PR-3）：`oj serve` 传入共享槽 Arc（ Extras/StableState 注入
    // 同一 Arc，槽指针构造期冻结、内容后填）；None = 空槽（oj test / exec / 嵌入式
    // 零接线，op 报 reload not available，fail-closed）。
    reload_slot: Option<Arc<only_js::bridge::reload_bridge::ReloadSlot>>,
    // 模块索引（v0.1.85 `--module-root`）：None = 今日布局（源树首层子目录 = 模块根）。
    // 装配期构造一次，注入 StableState 与 Extras——运行期别名、schema 归属、迁移、
    // 路由共用同一份判定。
    module_index: Option<Arc<ModuleIndex>>,
    // quiet=true 抑制插件装配横幅（oj exec 等一次性进程；穿参至 assemble_plugins）。
    quiet: bool,
) -> Result<Backend, String> {
    // PR-4：单 isolate 堆限额（u64 copy 提前取出，避免闭包借用 &Config）。
    let js_heap_limit = Some(cfg.server.js_heap_limit_bytes as usize);
    // 入参契约注册表（v0.1.44）：此刻为空，**路由表建成后**填充。
    // 共享 Arc 是刻意的 —— Bridge（make_bridge 闭包）先于路由表定义，写入后
    // 所有 Bridge（含已构造的）一同生效， Injection 顺序不再是约束。
    let input_contracts = Arc::new(std::sync::RwLock::new(InputContractRegistry::new()));
    // 其余非选中 redis key warn 忽略（仅 selected profile 参与装配）。
    let redis_key = profiles.redis.as_deref().unwrap_or("default");
    for (name, url) in cfg.redis.iter().filter(|(n, _)| n.as_str() != redis_key) {
        // 脱敏：redis URL 格式是 `redis://:password@host`，原样打出来（且会镜像进
        // logs/）等于明文泄漏凭据；排障认得 host 就够。
        eprintln!(
            "warn: redis '{name}' ({}) ignored (only redis.{redis_key} is used)",
            only_js::secret::redact(url)
        );
    }
    // loader：project_root 用 config_dir（api 相对 dir；dir 由调用方绝对化）。
    // strip_verbatim 去 Windows `\\?\` 前缀：canonicalize 与 referrer 目录（`to_file_path`
    // 剥前缀）同形，避免 `module_root_of` 词法前缀不一致误判「未找到模块根」。
    let loader = Arc::new(LoaderShared {
        project_root: only_js::bridge::strip_verbatim(
            &config_dir
                .canonicalize()
                .unwrap_or_else(|_| config_dir.to_path_buf()),
        ),
        ts,
    });
    // ext_boot：运行时创建期加载一次（bootstrap 的动态补充）。
    // specifier 在此冻结 `?v=<mtime>`：改文件须重启进程（池常驻，不做热重载）。
    let boot = ext_boot_spec(config_dir)?;
    // 插件装配（spec §5）：解析 plugins_dir → 清单严格/缺省扫描 → 校验 → 注册。
    // 自描述清单（PluginInfo）同时喂 Extras/StableState.plugins（JS 内省）与
    // `GET {base}/plugins`（AppState）。
    let mut registries = Registries::default();
    let (plugin_infos, loaded) = {
        let (infos, loaded) = assemble_plugins(
            cfg,
            top,
            config_dir,
            &mut registries,
            profiles.es.as_deref(),
            quiet,
        )
        .await
        .map_err(|e| format!("plugins: {e}"))?;
        (std::sync::Arc::new(infos), loaded)
    };
    // ojInfo() 数据源（与 `oj info` CLI 同源，`serve_cmd::assemble_ojinfo` 单一事实源）：
    // to_value 固化后注入 StableState/Extras——config 只含段名/键名（值一律不出），
    // 注入即公开。registries 尚未被消费（es/kv/generic 等槽位在下方逐次取出）。
    let oj_info: Arc<serde_json::Value> = Arc::new(
        serde_json::to_value(crate::serve_cmd::assemble_ojinfo(
            cfg,
            top,
            &loaded,
            &registries,
            None,
        ))
        .map_err(|e| format!("ojinfo: {e}"))?,
    );
    // KV：redis.<key> 存在 → 经 kv 插件 vtable connect（单例 fail-fast）；
    // 未声明 → InMemoryKV 内置兜底。
    let kv: Arc<dyn KVStore> = connect_kv(cfg, &registries, redis_key).await?;
    let es: Option<Arc<dyn EsBackend>> = registries.es;
    // 泛型轴注册表（插件自报的非类型化轴 → bootstrap `axis(name)`）：装配期冻结，
    // 与 make_bridge 的 Extras.generic_axes / StableState.generic_axes 同源。
    let generic_axes =
        only_js::bridge::generic_axis::registry_from(std::mem::take(&mut registries.generic));
    // U-15：管理面收编轴（`mgmt:` 段 `axes` 名单）——**不进** `axis()` 公开面，仅供 mgmt 面。
    let mgmt_axes =
        only_js::bridge::generic_axis::registry_from(std::mem::take(&mut registries.mgmt_generic));
    // REQ-PREDICT（v0.1.145）：预测引擎收编轴（`predict.axis`）——**不进** `axis()`
    // 公开面，只可经 `predict.run` 网关触达（特权旁路封堵）。
    let predict_axes = only_js::bridge::generic_axis::registry_from(std::mem::take(
        &mut registries.predict_generic,
    ));
    let predict_section = Arc::new(cfg.predict.clone());
    // PREDICT 取消票据注册表（阶段 3）：进程级单例——canonical StableState 与每个
    // Bridge（Extras）注入同一 Arc，保证 run 登记 / cancel 置位 / 迟到丢弃跨 Bridge 同源。
    let predict_cancelled = Arc::new(only_js::bridge::predict::CancelledTicketRegistry::new());
    // REQ-HNSW（v0.1.159，D1=A）：向量后端收编轴（`vector.axis`）——**不进** `axis()`
    // 公开面，只可经 `vector.*` 网关触达；进度票据注册表进程级单例跨 Bridge 同源。
    let vector_axes = only_js::bridge::generic_axis::registry_from(std::mem::take(
        &mut registries.vector_generic,
    ));
    let vector_section = Arc::new(cfg.vector.clone());
    let vector_progress = Arc::new(only_js::bridge::vector::VectorProgressRegistry::new());
    let mgmt_section = Arc::new(cfg.mgmt.clone());
    // 管理面登记表（进程级）：装配层构造一次，热更前后同一 Arc（与 tx_sessions 同款）。
    let mgmt = Arc::new(only_js::bridge::mgmt::MgmtRegistry::new(
        mgmt_section.max_entries,
        mgmt_section.max_per_owner,
    ));
    if mgmt_section.enabled {
        if mgmt_section.max_entries == 0 || mgmt_section.max_per_owner == 0 {
            return Err(
                "mgmt.enabled=true requires mgmt.max_entries >= 1 and mgmt.max_per_owner >= 1"
                    .to_string(),
            );
        }
        if mgmt_section.allow.is_unrestricted() {
            return Err(
                "mgmt.enabled=true requires mgmt.allow to declare at least one of \
                 modules/roles/tenants/sources (refusing an unrestricted management surface)"
                    .to_string(),
            );
        }
        if mgmt_section.axes.is_empty() {
            eprintln!(
                "warn: mgmt is enabled but mgmt.axes is empty -- no connector can register \
                 (add the generic axis names to claim them off the public axis() surface)"
            );
        }
    } else if !mgmt_section.axes.is_empty() {
        // 评审 R.1-P8：disabled 却收编轴 = 公开面静默少一个轴（违背 fail-loud）。
        eprintln!(
            "warn: mgmt is disabled but mgmt.axes is non-empty ({:?}) -- these axes are \
             claimed off the public axis() surface and unreachable; remove mgmt.axes or \
             set mgmt.enabled: true",
            mgmt_section.axes
        );
    }
    // blob：blob 段存在即启用；未声明 → None。`--blob` 选中的 profile 别名为 "default"。
    let blobs: Option<Arc<BlobRegistry>> = match &cfg.blob {
        None => None,
        Some(section) => Some(
            assemble_blobs(
                section,
                config_dir,
                base,
                registries.blob,
                profiles.blob.as_deref(),
            )
            .await?,
        ),
    };
    // fs：fs 段存在即启用（jail 到 root；root 相对 config_dir 解析）；root 不存在/
    // 非目录在 FsGrant::new fail-fast。未声明 → fs.* 报 NotCapable（fail-closed）。
    let fs_grant: Option<Arc<only_js::bridge::fs::FsGrant>> = match &cfg.fs {
        None => None,
        Some(section) => {
            let root = static_dir(config_dir, &section.root)?;
            Some(Arc::new(only_js::bridge::fs::FsGrant::new(
                &root,
                section.readonly,
            )?))
        }
    };
    // 逐 db 开库（未知 scheme 注册表 fail-fast）。
    let dbs = connect_dbs(&cfg.db, &registries.dbs, config_dir).await?; // 默认库重定向（v0.1.20）：`oj test` 走 db.test。未声明的库名 fail-fast——
    // 静默回落 default 等于把测试写在开发库上（正是本项要修的事故面）。
    if let Some(o) = &profiles.db
        && !dbs.contains_key(o)
    {
        let mut names: Vec<&str> = dbs.keys().map(|s| s.as_str()).collect();
        names.sort_unstable();
        return Err(format!(
            "--db {o:?} not declared in config (db keys: {names:?})"
        ));
    }
    if let Some(o) = &profiles.db {
        eprintln!("oj: default db redirected to {o:?} (migrate/seed/fixtures follow)");
    }
    // LIMIT 配置（db_query 段）：装配期校验（倒置区间 / 0 / 超硬顶 均 fail-fast）。
    let query_limits = cfg.db_query;
    query_limits.validate()?;
    // 迁移 gate 的执行留在 HTTP 层（from_config gate match）；此处仅做 schema 归属图。
    // 表归属守卫模式（§5.3）：warn（默认）| deny（违规拒绝）；非法值 fail-fast。
    let ownership_deny = ownership_deny_of(cfg)?;
    let sql_guard = sql_guard_of(cfg);
    // §4.8 归属图 + SchemaRegistry 复活。
    let (registry, modules) = build_schema_and_modules(
        trees,
        sql_guard,
        &cfg.tenant.shared_allow,
        module_index.as_deref(),
    )
    .await?;
    // platform 段装配（ojm 批次）：受控挂载根校验 + 抢注防护（特权名 ∩ 安装树
    // 模块名，豁免受控根产物 → fail-fast）+ grants 冻结。必须在
    // build_schema_and_modules 之后——安装树模块名集合取自其产物。
    let installed: std::collections::HashSet<String> =
        modules.values().map(|m| m.name.clone()).collect();
    let (platform_grant, exec_grant) = build_platform_grants(
        cfg,
        config_dir,
        &fs_grant,
        trees,
        &installed,
        module_index.as_deref(),
    )?;
    // 鉴权：守卫由 oj-auth 插件提供（缺插件 fail-fast 已在 build_registries 完成）；
    // jwt 原语配置注入 bridge Extras（JS 端点 jwt.sign/verify 用）。
    let auth: Option<Arc<dyn only_js::bridge::AuthGuard>> = match &cfg.auth {
        Some(a) if a.jwt_secret.trim().is_empty() => {
            return Err("auth.jwt_secret must not be empty".into());
        }
        Some(_) => registries
            .auth
            .map(only_js::bridge::plugin_loader::auth_guard_from_vtable),
        None => None,
    };
    let (jwt, oidc) = build_jwt_and_oidc(cfg, config_dir)?;
    let sso = build_sso(cfg); // v0.1.61：http_sso 段（'static 闭包外先算好）。
    let sso_for_closure = sso.clone(); // move 闭包（:1104）捕获自有副本。
    // 共享事件总线：按 `--broker` 选中的 profile（`config.broker` 命名 map）连接；
    // 段为空 → 进程内 Bus；给定 profile 不存在 → fail-fast。
    let bus = {
        let key = profiles.broker.as_deref().unwrap_or("default");
        let cfg_broker = if cfg.broker.is_empty() {
            None
        } else {
            Some(
                cfg.broker
                    .get(key)
                    .ok_or_else(|| {
                        let mut names: Vec<&str> = cfg.broker.keys().map(|s| s.as_str()).collect();
                        names.sort_unstable();
                        format!(
                            "--broker profile '{key}' not declared (available broker profiles: {names:?})"
                        )
                    })?
                    .to_owned(),
            )
        };
        registries
            .bus
            .connect(&cfg_broker)
            .await
            .map_err(|e| format!("broker: {e}"))?
    };
    // rooms_cluster 三面门禁 + boot 自回声探针（REF-04，v0.1.140）：本地 broker / 内存 KV
    // 下开旗是「假集群」（中继空转 / 锁与 CAS 进程本地假单飞）——启动拒绝，错误信息点名
    // 两个条件与修法；broker 已配集群而旗未开 = 回到静默单实例（原始故障模式）→ 告警不无声。
    let _relay = if cfg.ws.rooms_cluster {
        rooms_cluster_gate(bus.kind(), kv_is_distributed(cfg, redis_key))?;
        let (relay, probe) = only_js::bridge::relay::spawn_relay(bus.clone())
            .await
            .map_err(|e| format!("ws.rooms_cluster: {e}"))?;
        // wait 内部周期性重发探针（每轮 250ms）直到自回声或 10s 预算耗尽——
        // 消费组 join / 队列绑定期间的首帧丢弃不再误判为启动失败。
        probe
            .wait(&relay, std::time::Duration::from_secs(10))
            .await
            .map_err(|e| format!("ws.rooms_cluster: {e}"))?;
        eprintln!(
            "[oj-serve] ws.rooms_cluster: relay up (inst {})",
            relay.inst
        );
        Some(relay)
    } else {
        if bus.kind() != "local" {
            eprintln!(
                "[oj-serve] WARN: broker.kind = {} configured but ws.rooms_cluster is off — \
                 ws.broadcast stays process-local; cross-instance room fan-out disabled",
                bus.kind()
            );
        }
        None
    };
    // mail 后端（spec 2026-09-15）：顶层 smtp: 段 + oj-mail 插件 vtable。
    // 必须在 bus 之后——结果上送（`mail.result`）的扇出目标是同一总线实例。
    let mail = build_mail_backend(cfg, top, registries.mail, bus.clone())?;
    // exec/test 手工 runtime 不经 Bridge 构造（install 原只在 Bridge 构造期触发）——
    // 装配层显式装一次；幂等（覆写同一进程级弱引用，见 mail::install_mail_deliver）。
    if let Some(m) = &mail {
        only_js::bridge::mail::install_mail_deliver(m);
    }
    // ldap 后端：ldap: 段 + oj-ldap 插件 vtable（独立能力，无跨后端依赖）。
    let ldap = build_ldap_backend(cfg, top, registries.ldap)?;
    // mq 命名实例（spec §3/§7）：kafkas:/rabbits: 段 → 插件 connect → 命名 registry。
    let (kafkas, rabbits) = build_mq_registries(
        cfg,
        &registries.mq,
        profiles.kafka.as_deref(),
        profiles.rabbit.as_deref(),
    )
    .await?;
    // 部署期常量（config `vars:` 段，v0.1.25）：装配期冻结成只读 Arc（`vars.get` 唯一
    // 数据源），与 make_bridge 的 Extras.vars 同源。
    let vars = Arc::new(cfg.vars.clone());
    // db 访问控制策略表（`db_access:` 段，v0.1.89）：装配期校验（越界/矛盾 fail-loud）
    // 后冻结成只读 Arc，与 make_bridge 的 Extras.db_access 同源。
    let db_access = Arc::new(cfg.db_access.clone());
    db_access.defaults.validate("defaults")?;
    // 逐库条目是**覆盖**而非整条策略：校验的是合并后的生效策略（否则
    // `read_only` + `allow_ddl` 的矛盾可能只在合并后才浮现，装配期漏检）。
    for (alias, ov) in &db_access.by_db {
        ov.merge(&db_access.defaults).validate(alias)?;
    }
    // 动态数据源登记配置段（`db_client:`，L3 v0.1.91）：装配期 fail-loud 校验。
    // 安全红线：enabled=true 但 allow 四维全缺（is_unrestricted）→ 拒启动，防「开了忘配」全开（SSRF 面）。
    let db_client = Arc::new(cfg.db_client.clone());
    if db_client.enabled {
        if db_client.max_entries == 0 {
            return Err("db_client.enabled=true requires db_client.max_entries >= 1".to_string());
        }
        // U-7（v0.1.97）：0 = 不设限（DoS 面）；per-owner 上限大于全局上限是配置矛盾。
        if db_client.max_per_owner == 0 {
            return Err("db_client.enabled=true requires db_client.max_per_owner >= 1".to_string());
        }
        if db_client.max_streams == 0 {
            return Err("db_client.enabled=true requires db_client.max_streams >= 1".to_string());
        }
        if db_client.max_per_owner > db_client.max_entries {
            return Err(format!(
                "db_client.max_per_owner ({}) > db_client.max_entries ({}) is contradictory",
                db_client.max_per_owner, db_client.max_entries
            ));
        }
        if db_client.allow.is_unrestricted() {
            return Err(
                "db_client.enabled=true requires db_client.allow to declare at least one of \
                 modules/roles/tenants/sources (refusing to start with an open-but-unauthorized \
                 client registration surface)"
                    .to_string(),
            );
        }
    }
    // 跨请求事务会话（`db_session:`，L7 v0.1.95）：装配期 fail-loud 校验。
    // 与 db_client 同哲学——能力默认关，开了就必须配清楚（长事务占连接 + 放大脏读窗口）。
    let db_session = Arc::new(cfg.db_session.clone());
    if db_session.enabled {
        if db_session.allow.is_unrestricted() {
            return Err(
                "db_session.enabled=true requires db_session.allow to declare at least one of \
                 modules/roles/tenants/sources (refusing to open an unauthorized long-transaction \
                 surface)"
                    .to_string(),
            );
        }
        if db_session.max_sessions == 0 {
            return Err(
                "db_session.enabled=true requires db_session.max_sessions >= 1".to_string(),
            );
        }
        if db_session.max_per_owner == 0 {
            return Err(
                "db_session.enabled=true requires db_session.max_per_owner >= 1".to_string(),
            );
        }
        if db_session.max_per_owner > db_session.max_sessions {
            return Err(format!(
                "db_session.max_per_owner ({}) must not exceed db_session.max_sessions ({})",
                db_session.max_per_owner, db_session.max_sessions
            ));
        }
        if db_session.idle_timeout_secs == 0 {
            return Err(
                "db_session.enabled=true requires db_session.idle_timeout_secs >= 1".to_string(),
            );
        }
        if db_session.max_lifetime_secs < db_session.idle_timeout_secs {
            return Err(format!(
                "db_session.max_lifetime_secs ({}) must be >= db_session.idle_timeout_secs ({})",
                db_session.max_lifetime_secs, db_session.idle_timeout_secs
            ));
        }
        // sqlite 的进程内池刻意限 1 条连接（`:memory:` 与写锁语义使然）：一个存活会话会
        // 独占唯一连接，其余请求只能等 acquire 超时。生产用 mysql/postgres，这里只告警。
        for (alias, dsn) in &cfg.db {
            if dsn.starts_with("sqlite") {
                eprintln!(
                    "warn: db_session is enabled but db alias '{alias}' is sqlite \
                     (single pooled connection) — an open session will block other queries \
                     on this alias until it is committed/rolled back"
                );
            }
        }
    }
    // 安全审计（`audit:`，U-9 v0.1.98）：缺省开（有界环形、零凭据）；0 值拒启；
    // 读面不限制只 warn（新段不 brick 既有部署，但生产应收紧）。
    let audit = Arc::new(cfg.audit.clone());
    if audit.enabled {
        if audit.max_entries == 0 {
            return Err("audit.enabled=true requires audit.max_entries >= 1".to_string());
        }
        if audit.retention_secs == 0 {
            return Err("audit.enabled=true requires audit.retention_secs >= 1".to_string());
        }
        if audit.allow.is_unrestricted() && !quiet {
            eprintln!(
                "warn: audit is enabled but audit.allow is unrestricted — any caller may query \
                 audit events via audit.query (events are in-process and credential-free); \
                 tighten audit.allow in production"
            );
        }
    }
    let audit_store = Arc::new(only_js::bridge::audit::AuditStore::new(&audit));
    // 会话注册表（进程级）：装配层构造一次，Extras 与 StableState 共享同一 Arc——
    // 热更只 clone StableState，故已开会话跨热更存活（跨请求语义的应有结果）。
    let tx_sessions = Arc::new(only_js::bridge::db_session::TxSessionRegistry::new(
        (*db_session).clone(),
        audit_store.clone(),
    ));
    // 执行登记表（U-5 v0.1.96）：同 tx_sessions——装配层构造一次，热更前后同一 Arc
    // （存活流的可取消性跨热更有效）。
    let exec_sessions = Arc::new(only_js::bridge::db_exec::ExecRegistry::default());
    // 任务式导出（U-18 v0.1.104）：`db_export:` 段装配期校验（fail-loud 点名键），
    // 注册表同 tx_sessions——热更前后同一 Arc（在跑导出任务跨热更存活）。
    cfg.db_export.validate()?;
    let export_section = Arc::new(cfg.db_export.clone());
    let export_registry = Arc::new(only_js::bridge::db_export::ExportRegistry::new(
        &cfg.db_export,
    ));
    // 任务式批量导入（REQ-12 v0.1.115）：`db_import:` 段装配期校验（fail-loud 点名键），
    // 注册表同 tx_sessions——热更前后同一 Arc（在跑导入任务跨热更存活）。
    cfg.db_import.validate()?;
    let import_section = Arc::new(cfg.db_import.clone());
    let import_registry = Arc::new(only_js::bridge::db_import::ImportRegistry::new(
        &cfg.db_import,
    ));
    // 运行期连接工厂（与装配期同集：含插件 mysql/postgres）；config 目录作为 sqlite 相对路径基准。
    let db_backend = Arc::new(registries.dbs.clone());
    let config_dir_arc = Arc::new(config_dir.to_path_buf());
    // 运行期凭据密钥（U-10 v0.1.101，`secret.seal/open`）：公钥 = secrets.public_key_path
    // > 私钥推导（部署机为解封 ENC[...] 本就持有私钥）；皆缺 = None（op 层 fail-closed）。
    // 显式 public_key_path 配错 → 装配期 fail-loud（配了就要对）。
    let secret_keys = only_js::secret::load_runtime_keys(
        cfg.secrets.public_key_path.as_deref(),
        cfg.secrets.private_key_path.as_deref(),
        config_dir,
    )
    .map_err(|e| format!("secrets: {e}"))?
    .map(Arc::new);
    // blob 动态后端注册表（REQ-A v0.1.147）：进程级（exec_sessions 同款——装配层构造
    // 一次，Extras 与 StableState 共享同一 Arc，后端重建型 reload 也存活）。工厂 = 已加载
    // blob 轴 vtable；旋钮 blob: 段（整段 restart_pending，进程内冻结）。
    let blob_dynamic = Arc::new(only_js::bridge::blob_dynamic::BlobDynamicRegistry::new(
        registries.blob.map(|vt| {
            Arc::new(only_js::bridge::blob_dynamic::PluginBlobFactory { vt })
                as std::sync::Arc<dyn only_js::bridge::blob_dynamic::DynamicBlobFactory>
        }),
        only_js::bridge::blob_dynamic::BlobDynamicCfg::from_section(
            cfg.blob
                .as_ref()
                .map(|b| b.allow_dynamic_backends)
                .unwrap_or(false),
            cfg.blob
                .as_ref()
                .map(|b| b.max_dynamic_backends)
                .unwrap_or(20),
            cfg.blob
                .as_ref()
                .map(|b| b.dynamic_deny_private_endpoints)
                .unwrap_or(false),
        ),
    ));
    // 上传上限（REQ-F v0.1.147）：(直传 PUT 硬顶，单 part 咨询值)——闭包外预取
    // （cfg 引用不可进 'static make_bridge 闭包）。
    let blob_upload_limits = (
        cfg.server.blob_upload_max_bytes,
        cfg.blob
            .as_ref()
            .map(|b| b.upload_part_max_bytes)
            .unwrap_or(5 * 1024 * 1024 * 1024),
    );
    // 运行期动态登记注册表（per-process 硬上限 = max_entries；U-7：per-owner 与流预算同源配置）。
    let client_dbs = Arc::new(only_js::bridge::ClientDbRegistry::with_caps(
        db_client.max_entries,
        db_client.max_per_owner,
        db_client.max_streams,
    ));
    // 运行期动态授权表（U-1 v0.1.93）：壳 Arc 不可变、内部 Mutex 变动，起始空。
    // 仅作用于动态登记别名（见 db_policy::policy_for），静态 config 兜底不受影响。
    let db_access_rt: Arc<
        std::sync::Mutex<std::collections::HashMap<String, only_js::bridge::db_policy::DbAccess>>,
    > = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    // db 默认库重定向需进入 'static 工厂闭包，先取出 owned（profiles 是借用，不能捕获）。
    let db_override = profiles.db.clone();
    // 单一工厂（内省 / actor 池 / WS 连接共享同一 Bus 与 Extras）——闭包捕获全 Arc，
    // Clone 即共享。tasks_flag 参数化：None = HTTP 桥，Some = 任务桥。
    // cfg 只以 Copy 字段（allow_as_tenant）进入闭包：引用不得活进 'static 工厂，
    // 故先解出值再捕获（stable 单源之前 from_config 持 cfg 的等价写法）。
    let allow_as_tenant = cfg.tenant.allow_as_tenant;
    // SQL 执行追踪（v0.1.51）：dev 默认开、release 默认关，config 段可强制覆盖。
    let sql_trace = only_js::bridge::sql_trace::SqlTraceConfig::resolve(&cfg.db_trace, ts);
    // 热更触发槽（ojm PR-3）：None → 空槽（oj test / exec / 嵌入式形态，op 报
    // reload not available，fail-closed）。解析成 owned Arc——工厂闭包 Extras 与
    // StableState 注入同一 Arc，槽指针构造期冻结、内容由装配层后填。
    let reload_slot = reload_slot.unwrap_or_else(|| Arc::new(std::sync::OnceLock::new()));
    // bridge.call 派发槽（v0.1.131 上游 R7）：同 reload 的槽位惯例——Extras 与
    // StableState 注入同一 Arc；槽**可换代**（评审 #1），hook 由 serve::app_with_exec
    // 每代 install 覆盖，bridge.call 永随当前代。
    let dispatch_slot: Arc<only_js::bridge::dispatch_bridge::DispatchSlot> =
        Arc::new(only_js::bridge::dispatch_bridge::DispatchSlot::new());
    // 单实例换代槽（v0.1.122 D3）：registry/modules/tenant 旗标打包单指针，
    // make_bridge_of 与 Backend 共享同一 Arc —— 热更 swap 后全 Bridge 同步可见。
    let assembly_slot: AssemblySlot = Arc::new(std::sync::RwLock::new(Arc::new(PerGenAssembly {
        registry: Arc::new(registry.clone()),
        modules: modules.clone(),
        sql_guard,
        ownership_deny,
        allow_as_tenant: cfg.tenant.allow_as_tenant,
    })));
    // worker plane 槽（v0.1.150 P1a T5）：闭包读 Weak（manager 建成回填后 upgrade）
    // ——解「manager→make→槽→manager」强环；嵌套 worker 的 StableState.work 烘焙链
    // 由此拿回同一 manager。
    let work_slot: Arc<
        std::sync::OnceLock<std::sync::Weak<only_js::bridge::work_pool::WorkerManager>>,
    > = Arc::new(std::sync::OnceLock::new());
    // chrome plane（REQ-U7a v0.1.153 P4）：进程级单例——ChromeManager::new 零副作用
    // （不拉线程、不 sweep，首启懒拉泵）且不依赖桥装配（与 WorkerManager 需 make 闭包
    // 不同），先建后闭包、强 Arc 直进 Extras/StableState。profile root 按进程分目录
    // （config_dir/.oj-chrome/p<pid>）：单例是 per-process 的，两进程同 root 会在同一
    // inst-<id> 子目录互踩 Chrome ProcessSingleton。`chrome:` 段以进程内首次装配为准
    //（热更沿用同一 manager——profile/会话天然跨代；段变更须重启进程）。
    let chrome_mgr = chrome_singleton(
        &cfg.chrome,
        &config_dir
            .join(".oj-chrome")
            .join(format!("p{}", std::process::id())),
    );
    let make_bridge_of = {
        let (dbs, kv, loader, es, bus) = (
            dbs.clone(),
            kv.clone(),
            loader.clone(),
            es.clone(),
            bus.clone(),
        );
        let work_slot = work_slot.clone();
        let blobs = blobs.clone();
        let kafkas = kafkas.clone();
        let rabbits = rabbits.clone();
        let (registry, modules, ownership_deny) =
            (registry.clone(), modules.clone(), ownership_deny);
        // 影子绑定：`move` 捕获的是这里的副本，外层 `boot` 仍可供后续 StableState 使用。
        let plugins = (*plugin_infos).clone();
        // 换代槽（v0.1.122 D3）：闭包与 Backend 共享同一 Arc。
        let assembly_slot = assembly_slot.clone();
        let boot = boot.clone();
        let jwt = jwt.clone();
        let oidc = oidc.clone();
        let mail = mail.clone();
        let ldap = ldap.clone();
        // db_override 已是 owned（上方从 profiles.db 克隆），闭包内直接复用。
        // 影子绑定：`move` 捕获的是这里的副本（外层 vars 仍供后续 StableState 使用）。
        let vars = vars.clone();
        // 影子绑定：同 vars —— 闭包带走的是这里的副本（外层 db_access 仍供 StableState 使用）。
        let db_access = db_access.clone();
        // 影子绑定：同 db_access —— 闭包带走的是这里的副本（外层 db_client/client_dbs/
        // db_backend/config_dir 仍供下方直接 StableState 使用）。
        let db_client = db_client.clone();
        // 影子绑定：同 db_client —— 会话配置与注册表也须与 StableState 同一 Arc。
        let db_session = db_session.clone();
        let tx_sessions = tx_sessions.clone();
        let export_section = export_section.clone();
        let export_registry = export_registry.clone();
        let import_section = import_section.clone();
        let import_registry = import_registry.clone();
        let audit = audit.clone();
        let audit_store = audit_store.clone();
        let exec_sessions = exec_sessions.clone();
        let mgmt_section = mgmt_section.clone();
        let mgmt_axes = mgmt_axes.clone();
        let predict_section = predict_section.clone();
        let predict_axes = predict_axes.clone();
        let predict_cancelled = predict_cancelled.clone();
        let vector_section = vector_section.clone();
        let vector_axes = vector_axes.clone();
        let vector_progress = vector_progress.clone();
        let secret_keys = secret_keys.clone();
        let blob_dynamic = blob_dynamic.clone();
        let mgmt = mgmt.clone();
        let client_dbs = client_dbs.clone();
        let db_access_rt = db_access_rt.clone();
        let db_backend = db_backend.clone();
        let config_dir_arc = config_dir_arc.clone();
        // 影子绑定：同 vars/js_heap_limit —— 闭包带走的是这里的副本。
        let input_contracts = input_contracts.clone();
        let fs_grant = fs_grant.clone();
        let generic_axes = generic_axes.clone();
        // platform/exec grants（ojm 批次；下方 build_platform_grants 产物，同一 Arc）。
        let platform_grant = platform_grant.clone();
        let exec_grant = exec_grant.clone();
        // 模块索引（v0.1.85）：闭包带走副本，与 StableState.module_index 同一 Arc。
        let module_index = module_index.clone();
        // 热更触发槽（ojm PR-3）：闭包带走副本，与 StableState.reload 同一 Arc。
        let reload_slot = reload_slot.clone();
        // bridge.call 派发槽（v0.1.131）：闭包带走副本，与 StableState.dispatch 同一 Arc。
        let dispatch_slot = dispatch_slot.clone();
        // 影子绑定：同 vars —— 闭包带走的是这里的副本（外层 oj_info 仍供 StableState 使用）。
        let oj_info = oj_info.clone();
        // chrome plane（REQ-U7a v0.1.153 P4）：闭包带走副本，与 StableState.chrome 同一 Arc。
        let chrome_mgr = chrome_mgr.clone();
        move |tasks_flag: Option<Arc<std::sync::atomic::AtomicBool>>| {
            Bridge::with_dbs_and_loader(
                dbs.clone(),
                kv.clone(),
                registry.clone(),
                false,
                Some(loader.clone()),
                Extras {
                    // 换代槽（v0.1.122 D3）：Some = registry/modules/tenant 旗标全部走槽
                    // （StableState.with_dbs_and_loader 的 extras 回退臂不生效）。
                    assembly: Some(assembly_slot.clone()),
                    module_index: module_index.clone(),
                    blobs: blobs.clone(),
                    es: es.clone(),
                    bus: Some(bus.clone()),
                    plugins: plugins.clone(),
                    modules: modules.clone(),
                    ownership_deny,
                    sql_guard,
                    allow_as_tenant,
                    db_override: db_override.clone(),
                    query_limits,
                    sql_trace,
                    boot: boot.clone(),
                    // jwt 原语配置（auth 解耦：JS 端点 jwt.sign/verify 数据源）。
                    jwt: jwt.clone(),
                    // oidc 原语配置（OIDC 解耦：JS 端点 oidc.sign/verify/jwks 数据源）。
                    oidc: oidc.clone(),
                    // http_sso 段（v0.1.61：JS 登录端点 sso.providers 数据源）。
                    sso: sso_for_closure.clone(),
                    // mq 命名实例（T7 装配注入；此处空表兜底，编译占位）。
                    kafkas: Some(kafkas.clone()),
                    rabbits: Some(rabbits.clone()),
                    tasks_flag,
                    // mail 后端（smtp: 段 + oj-mail 插件；未配置/未加载 = None）。
                    mail: mail.clone(),
                    // ldap 后端（ldap: 段 + oj-ldap 插件；未配置/未加载 = None）。
                    ldap: ldap.clone(),
                    db_access: Some(db_access.clone()),
                    db_client: Some(db_client.clone()),
                    db_session: Some(db_session.clone()),
                    tx_sessions: Some(tx_sessions.clone()),
                    audit_section: Some(audit.clone()),
                    audit: Some(audit_store.clone()),
                    exec_sessions: Some(exec_sessions.clone()),
                    export_section: Some(export_section.clone()),
                    export_registry: Some(export_registry.clone()),
                    import_section: Some(import_section.clone()),
                    import_registry: Some(import_registry.clone()),
                    mgmt_section: Some(mgmt_section.clone()),
                    mgmt_axes: Some(mgmt_axes.clone()),
                    predict_section: Some(predict_section.clone()),
                    predict_axes: Some(predict_axes.clone()),
                    predict_cancelled: Some(predict_cancelled.clone()),
                    vector_section: Some(vector_section.clone()),
                    vector_axes: Some(vector_axes.clone()),
                    vector_progress: Some(vector_progress.clone()),
                    mgmt: Some(mgmt.clone()),
                    // 运行期凭据密钥（U-10）：与 StableState.secret_keys 同源。
                    secret_keys: secret_keys.clone(),
                    // blob 动态后端注册表（REQ-A）：与 StableState.blob_dynamic 同一 Arc。
                    blob_dynamic: Some(blob_dynamic.clone()),
                    // 上传上限（REQ-F）：闭包外预取值（cfg 引用不可进 'static 闭包）。
                    blob_upload_limits: Some(blob_upload_limits),
                    client_dbs: Some(client_dbs.clone()),
                    db_access_rt: Some(db_access_rt.clone()),
                    db_backend: Some(db_backend.clone()),
                    config_dir: Some(config_dir_arc.clone()),
                    vars: vars.clone(),
                    js_heap_limit,
                    input_contracts: Some(input_contracts.clone()),
                    // fs 授权（v0.1.53；config fs: 段）：与 StableState.fs 同一 Arc。
                    fs: fs_grant.clone(),
                    // platform/exec 授权（ojm 批次；config platform: 段）：与 StableState 同一 Arc。
                    platform: platform_grant.clone(),
                    exec: exec_grant.clone(),
                    // 热更触发槽（ojm PR-3）：与 StableState.reload 同一 Arc（槽位后填）。
                    reload: reload_slot.clone(),
                    // bridge.call 派发槽（v0.1.131）：与 StableState.dispatch 同一 Arc。
                    dispatch: Some(dispatch_slot.clone()),
                    // 泛型轴注册表：与 StableState.generic_axes 同一 Arc。
                    generic_axes: Some(generic_axes.clone()),
                    // ojInfo() 数据源：与 StableState.oj_info 同一 Arc（`oj info` CLI 同源）。
                    oj_info: Some(oj_info.clone()),
                    // worker plane（v0.1.150 P1a T5）：manager 经槽注入（Weak upgrade）——
                    // serve/exec/test 三形态同一装配点，None 仅在 manager 建成前不可达。
                    work: work_slot.get().and_then(std::sync::Weak::upgrade),
                    // chrome plane（REQ-U7a v0.1.153 P4）：进程级单例强 Arc 直注。
                    chrome: Some(chrome_mgr.clone()),
                },
            )
        }
    };
    // worker plane（v0.1.150 P1a T5）：manager 随 Backend 装配单例——serve / exec /
    // test 三形态同一份（本函数是共同装配点；热更复用 Backend 不重建，manager 天然
    // 跨代存活，do_reload 只做 bump+sweep）。`work:` 配置（cfg.work）在此转换为
    // 运行期预算面；default_heap = server.js_heap_limit（worker 显式缺省同源）。
    let make_bridge_of: Arc<
        dyn Fn(Option<Arc<std::sync::atomic::AtomicBool>>) -> Bridge + Send + Sync,
    > = Arc::new(make_bridge_of);
    let work_mgr = {
        let f = make_bridge_of.clone();
        let mgr = only_js::bridge::work_pool::WorkerManager::new(
            Arc::new(move || f(None)),
            only_js::bridge::work_pool::WorkLimits::from_cfg(&cfg.work, js_heap_limit),
        );
        // 每进程恰一次装配约束：OnceLock 二次 set 被静默丢弃（`let _`）——新 manager
        // Weak 不入槽，桥读槽得旧 Weak（旧 manager 已亡则 upgrade 失败落 `work: None`）。
        let _ = work_slot.set(Arc::downgrade(&mgr));
        mgr
    };
    // 共享 StableState：与 actor 工厂同一组后端 Arc（StableState 唯一构造点——
    // 原 from_config 尾部的组装段迁入，「单一 StableState」不变量由此得到唯一载体）。
    let stable = Arc::new(StableState {
        kv: kv.clone(),
        seq_ensured: std::sync::Mutex::new(std::collections::HashSet::new()),
        dbs: dbs.clone(),
        // registry/modules/tenant 旗标（v0.1.122 D3）迁移进换代槽：读写统一走
        // stable.assembly_snapshot() / swap_assembly()。
        assembly: assembly_slot,
        loader: Some(loader.clone()),
        module_index: module_index.clone(),
        blobs: blobs
            .clone()
            .unwrap_or_else(|| Arc::new(BlobRegistry::new())),
        bus: bus.clone(),
        es: es.clone(),
        plugins: (*plugin_infos).clone(),
        db_override: profiles.db.clone(),
        query_limits,
        sql_trace,
        boot: boot.clone(),
        jwt: jwt.clone(),         // 与 make_bridge 的 Extras.jwt 同源。
        oidc: oidc.clone(),       // 与 make_bridge 的 Extras.oidc 同源。
        sso: sso.clone(),         // 与 make_bridge 的 Extras.sso 同源。
        kafkas: kafkas.clone(),   // 与 make_bridge 的 Extras.kafkas 同源。
        rabbits: rabbits.clone(), // 与 make_bridge 的 Extras.rabbits 同源。
        tasks_flag: None,
        sql_memo: std::sync::Mutex::new(std::collections::HashMap::new()),
        mail: mail.clone(), // 与 make_bridge 的 Extras.mail 同源（同一 Arc）。
        ldap: ldap.clone(), // 与 make_bridge 的 Extras.ldap 同源（同一 Arc）。
        vars: vars.clone(), // 与 make_bridge 的 Extras.vars 同源（同一 Arc）。
        db_access: db_access.clone(), // 与 make_bridge 的 Extras.db_access 同源（同一 Arc）。
        db_client: db_client.clone(), // 与 make_bridge 的 Extras.db_client 同源（同一 Arc）。
        db_session: db_session.clone(), // 与 make_bridge 的 Extras.db_session 同源（同一 Arc）。
        client_dbs: client_dbs.clone(), // 与 make_bridge 的 Extras.client_dbs 同源（同一 Arc）。
        tx_sessions: tx_sessions.clone(), // 与 make_bridge 的 Extras.tx_sessions 同一注册表。
        audit_section: audit.clone(), // 与 make_bridge 的 Extras.audit_section 同一 Arc。
        audit: audit_store.clone(), // 与 make_bridge 的 Extras.audit 同一存储。
        exec_sessions: exec_sessions.clone(), // 与 make_bridge 的 Extras.exec_sessions 同一注册表。
        export_section: export_section.clone(), // 与 make_bridge 的 Extras.export_section 同一 Arc。
        export_registry: export_registry.clone(), // 与 make_bridge 的 Extras.export_registry 同一注册表。
        import_section: import_section.clone(), // 与 make_bridge 的 Extras.import_section 同一 Arc。
        import_registry: import_registry.clone(), // 与 make_bridge 的 Extras.import_registry 同一注册表。
        mgmt_section: mgmt_section.clone(), // 与 make_bridge 的 Extras.mgmt_section 同一 Arc。
        mgmt_axes: mgmt_axes.clone(),       // 与 make_bridge 的 Extras.mgmt_axes 同一注册表。
        predict_section: predict_section.clone(), // 与 Extras.predict_section 同一 Arc。
        predict_axes: predict_axes.clone(), // 与 Extras.predict_axes 同一注册表。
        predict_cancelled: predict_cancelled.clone(), // 与 Extras.predict_cancelled 同一注册表。
        vector_section: vector_section.clone(), // 与 Extras.vector_section 同一 Arc。
        vector_axes: vector_axes.clone(),   // 与 Extras.vector_axes 同一注册表。
        vector_progress: vector_progress.clone(), // 与 Extras.vector_progress 同一注册表。
        mgmt: mgmt.clone(),                 // 与 make_bridge 的 Extras.mgmt 同一登记表。
        secret_keys: secret_keys.clone(),   // 与 make_bridge 的 Extras.secret_keys 同源。
        blob_dynamic: blob_dynamic.clone(), // 与 make_bridge 的 Extras.blob_dynamic 同一注册表。
        blob_upload_limits: (
            cfg.server.blob_upload_max_bytes,
            cfg.blob
                .as_ref()
                .map(|b| b.upload_part_max_bytes)
                .unwrap_or(5 * 1024 * 1024 * 1024),
        ), // 与 make_bridge 的 Extras.blob_upload_limits 同源。
        db_access_rt: db_access_rt.clone(), // 与 make_bridge 的 Extras.db_access_rt 同源（同一 Arc）。
        db_backend: db_backend.clone(), // 与 make_bridge 的 Extras.db_backend 同源（同一 Arc）。
        config_dir: config_dir_arc.clone(), // 与 make_bridge 的 Extras.config_dir 同源（同一 Arc）。
        input_contracts: Some(input_contracts.clone()),
        js_heap_limit,
        fs: fs_grant.clone(), // 与 make_bridge 的 Extras.fs 同一 Arc。
        platform: platform_grant.clone(), // 与 make_bridge 的 Extras.platform 同一 Arc。
        exec: exec_grant.clone(), // 与 make_bridge 的 Extras.exec 同一 Arc。
        // 热更触发槽（ojm PR-3）：与 make_bridge 的 Extras.reload 同一 Arc
        // （槽指针构造期冻结；oj serve 装配层在 ReloadState 就绪后 set）。
        reload: reload_slot,
        // bridge.call 派发槽（v0.1.131）：与 make_bridge 的 Extras.dispatch 同一 Arc。
        dispatch: dispatch_slot.clone(),
        generic_axes,         // 与 make_bridge 的 Extras.generic_axes 同一 Arc。
        oj_info,              // 与 make_bridge 的 Extras.oj_info 同一 Arc（ojInfo() 数据源）。
        work: Some(work_mgr), // worker plane（v0.1.150 P1a T5）：与 Extras.work 同一 manager。
        chrome: Some(chrome_mgr.clone()), // chrome plane（REQ-U7a P4）：与 Extras.chrome 同一 Arc。
    });
    Ok(Backend {
        stable,
        auth_guard: auth,
        make_bridge_of, // 已是 Arc<dyn Fn(Option<…>) -> Bridge>（worker 槽接线时统一包 Arc）。
        input_contracts,
    })
}
