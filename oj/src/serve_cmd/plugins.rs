//! 插件装配（v0.2.3 自 mod.rs 拆出）：第一方轴适配器（plugin_cfg）、双配置源闸门
//! （es/kv/mail/ldap）、注册表构建、`assemble_plugins` 装配入口与启动横幅。

use std::collections::HashMap;
use std::path::Path;

use only_js::bridge::plugin_loader::{
    LoadedPlugin, PluginManifestEntry, host_context, load_manifest, load_scanned,
    resolve_plugins_dir,
};
use only_js::bridge::plugin_loader::{bus_backend, db_backend, es_backend};
use only_js::bridge::{BusBackendRegistry, DbBackendRegistry};
use only_js::{config, config::Config};

use super::{PluginInfo, Registries};
/// 装配层把宿主侧解析出的跨后端参数经 cfg JSON 注入插件（spec §3 有意的边界；
/// cfg 按值传入，插件须持久化时自行持有副本）。
/// 第一方轴适配器清单（实际适配分支在 plugin_cfg 的 match；此表供测试与
/// plugin_loader::AXES 对账，防止两表失步——适配器打空）。加新第一方轴时在此登记。
#[cfg(test)]
pub(crate) const ADAPTER_AXES: &[&str] = &["es", "auth", "mail", "ldap"];

/// A5：mail 的**双配置源**闸门（装配期 fail-fast）。
///
/// `plugin_cfg` 对 mail 有两条来源：非空 `plugins.mail`（原样透传）与顶层 `smtp:` 段
/// （适配器臂）；**前者静默胜出**。运维若在 `smtp:` 里改了白名单/凭据（或反之），改动会
/// 悄无声息地不生效——典型的「静默遮蔽」。故两者**皆非空**时装配期直接报错，明确「二选一」，
/// 与 es/kv「声明即校验」同一取向（配置写错在装配期暴露，不静默改变语义）。
///
/// 「非空」判定与 `plugin_cfg` 的选用条件逐条对齐：`plugins.mail` 是**非空对象**；
/// `smtp:` 段则要求**有实质内容**（profile 或 `workers`/`queue_capacity`）——
/// `smtp: {}`（空段）本来就被视作未配置，不算冲突（`plugins: {mail: {}}` 空对象同理，
/// 它是「回落适配器」而非透传）。
/// A5-ldap：`plugins.ldap` 透传与顶层 `ldap:` 段皆非空 → 配置错误（透传静默胜出，
/// 运维改 `ldap:` 会「改了不生效」）。判定与 `plugin_cfg` 选用条件对齐：
/// `plugins.ldap` = 非空对象；`ldap:` 段 = Some 且非空 map。
pub(crate) fn check_ldap_cfg_sources(cfg: &Config) -> Result<(), String> {
    let passthrough = cfg
        .plugins
        .get("ldap")
        .is_some_and(|v| v.as_object().is_some_and(|o| !o.is_empty()));
    let section_nonempty = cfg
        .ldap
        .as_ref()
        .is_some_and(|v| v.as_mapping().is_some_and(|m| !m.is_empty()));
    if passthrough && section_nonempty {
        return Err(
            "config declares both a non-empty `ldap:` section and a non-empty `plugins.ldap` \
             entry: pick one (`ldap:` is the standard form; `plugins.ldap` is a raw passthrough \
             that silently wins over `ldap:` and bypasses its typed parsing)"
                .to_string(),
        );
    }
    Ok(())
}

pub(crate) fn check_mail_cfg_sources(cfg: &Config) -> Result<(), String> {
    let passthrough = cfg
        .plugins
        .get("mail")
        .is_some_and(|v| v.as_object().is_some_and(|o| !o.is_empty()));
    let smtp_nonempty = cfg.smtp.as_ref().is_some_and(|s| {
        s.workers.is_some() || s.queue_capacity.is_some() || !s.profiles.is_empty()
    });
    if passthrough && smtp_nonempty {
        return Err(
            "config declares both a non-empty `smtp:` section and a non-empty `plugins.mail` \
             entry: pick one (`smtp:` is the standard form; `plugins.mail` is a raw passthrough \
             that silently wins over `smtp:` and bypasses its typed parsing)"
                .to_string(),
        );
    }
    Ok(())
}

/// cfg 回落：plugins.<name> 非空对象原样透传 → 轴适配器 → "{}"。
/// schema 归插件所有：插件在 init 校验，非法即 Err fail-fast（宿主不解释字段）。
/// **唯一例外**：`"mail"` 的适配器产物同时是**宿主**的白名单校验面（`MailConfig::from_value`
/// 吃同一份 JSON）——故 white-list/并发/凭据字段必须一并过线，两条路（透传与适配器）
/// 都得让宿主看得见 `allowed_*`，否则宿主与插件配置面分叉。
/// `pub(crate)`：`app::build_mail_backend` 复用同一份产物（单一真相源）。
///
/// 两条 mail 来源同时非空是**配置错误**：见 [`check_mail_cfg_sources`]（装配期 fail-fast）。
/// `es_profile`：CLI `--es <profile>` 选定的 profile（None → 默认 `default`）。仅 "es" 分支使用，
/// 用于从命名 map `cfg.es` 挑 endpoint 发给插件 init；给定 profile 不存在 → 返回错误串（调用方 fail-fast）。
pub(crate) fn plugin_cfg(
    cfg: &Config,
    top: &serde_json::Value,
    name: &str,
    config_key: Option<&str>,
    es_profile: Option<&str>,
) -> Result<String, String> {
    if let Some(v) = cfg.plugins.get(name)
        && v.as_object().is_some_and(|o| !o.is_empty())
    {
        return Ok(v.to_string());
    }
    // 第 2 级：插件自报 config key（oj_plugin_config_key，T3 探测）→ 全量顶层 Value
    // 查找（含宿主已知段——段是读不是占；撞已知名是合法场景，评审 H2 的静默 {} 洞
    // 由此消解；未声明该段的插件仍走下面按名遗留臂 es/auth/mail/ldap）。
    if let Some(k) = config_key {
        if let Some(v) = top.get(k) {
            return serde_json::to_string(v).map_err(|e| format!("plugin cfg section '{k}': {e}"));
        }
        return Ok("{}".to_string()); // 段可选是既有语义
    }
    match name {
        "es" => {
            let key = es_profile.unwrap_or("default");
            match cfg.es.get(key) {
                Some(es) => Ok(serde_json::json!({ "endpoint": es.endpoint }).to_string()),
                None => {
                    if es_profile.is_some() {
                        let mut keys: Vec<&str> = cfg.es.keys().map(|s| s.as_str()).collect();
                        keys.sort_unstable();
                        return Err(format!(
                            "--es profile '{key}' not declared (available es profiles: {keys:?})"
                        ));
                    }
                    Ok("{}".to_string())
                }
            }
        }
        "auth" => match &cfg.auth {
            Some(a) => {
                let mut v = serde_json::json!({
                    "jwt_secret": a.jwt_secret,
                    "signing_method": a.signing_method,
                    // 插件只吃路径字符串（v0.1.23 起宿主支持条目对象形态，插件侧零改动）。
                    "anonymous_paths": only_js::config::anon_paths(&a.anonymous_paths),
                });
                // oj-4：cookie 会话形态原样透传（schema 归插件；缺省不带该键 = 关闭）。
                if let Some(c) = &a.cookie {
                    v["cookie"] = c.clone();
                }
                Ok(v.to_string())
            }
            None => Ok("{}".to_string()),
        },
        // mail（spec 2026-09-15）：顶层 `smtp:` 段 → oj-mail 插件 cfg。
        // 段缺省/空 → "{}"（插件零 profile；装配层视作未配置，不挂 mail 后端）。
        "mail" => match &cfg.smtp {
            Some(s) => Ok(serde_json::to_string(s).unwrap_or_else(|_| "{}".to_string())),
            None => Ok("{}".to_string()),
        },
        // ldap：顶层 `ldap:` 段（不透明 map）→ oj-ldap 插件 cfg。
        // 段缺省/空 → "{}"（插件零实例；装配层视作未配置，不挂 ldap 后端）。
        "ldap" => match &cfg.ldap {
            Some(l) => Ok(serde_json::to_string(l).unwrap_or_else(|_| "{}".to_string())),
            None => Ok("{}".to_string()),
        },
        _ => Ok("{}".to_string()),
    }
}

/// 注册：插件后端（插件先于内置）→ 内置后端。
/// es 为键选式单后端：cfg es: 声明 + 恰好一个 es 插件 → FfiEsBackend(handle 0)；
/// 「配置声明了能力但插件未装」→ fail fast（§2 闸门）；多个 es 注册冲突 → fail fast。
/// db 为认领式：内置 sqlite/memory 打底 + 每个插件 db 工厂注册（scheme 交集冲突 → fail fast）。
/// blob 为键选式单后端 vtable 槽：多个 blob 插件冲突 fail fast；「s3 驱动但无 blob 插件」
/// 在 assemble_blobs 逐后端判定（driver != local 且无插件 → fail fast）。
/// bus 为键选式注册表：内置 local 打底 + 每个插件 bus 工厂注册（kind 冲突 fail fast；
/// kafka/rabbitmq kind 未装插件 → "unknown broker kind" 明确报错）。
pub(crate) fn build_registries(
    cfg: &Config,
    loaded: &[LoadedPlugin],
) -> Result<Registries, String> {
    let es_plugins: Vec<&LoadedPlugin> = loaded
        .iter()
        .filter(|p| p.registrations.es.is_some())
        .collect();
    if !cfg.es.is_empty() && es_plugins.is_empty() {
        return Err(
            "config declares [es] but no es plugin loaded (run `cargo xtask plugin es`)"
                .to_string(),
        );
    }
    if es_plugins.len() > 1 {
        return Err("plugins conflict: multiple plugins register es backend".to_string());
    }
    let es = es_plugins.first().and_then(|p| es_backend(p));
    let mut dbs = DbBackendRegistry::builtin();
    for p in loaded {
        if let Some(be) = db_backend(p).map_err(|e| format!("plugins db assembly: {e}"))? {
            dbs.register(be)
                .map_err(|e| format!("plugins db register: {e}"))?;
        }
    }
    let blob_plugins: Vec<&LoadedPlugin> = loaded
        .iter()
        .filter(|p| p.registrations.blob.is_some())
        .collect();
    if blob_plugins.len() > 1 {
        return Err("plugins conflict: multiple plugins register blob backend".to_string());
    }
    let blob = blob_plugins.first().and_then(|p| p.registrations.blob);
    let mut bus = BusBackendRegistry::builtin();
    for p in loaded {
        if let Some(be) = bus_backend(p) {
            bus.register(be)
                .map_err(|e| format!("plugins bus register: {e}"))?;
        }
    }
    // kv 键选式单 vtable 槽（Task 4.4）：多 kv 插件冲突 fail fast；redis.default 声明
    // 但无 kv 插件 → 在 start() 装配 kv 时 fail fast（未声明走 InMemoryKV，不进插件）。
    let kv_plugins: Vec<&LoadedPlugin> = loaded
        .iter()
        .filter(|p| p.registrations.kv.is_some())
        .collect();
    if kv_plugins.len() > 1 {
        return Err("plugins conflict: multiple plugins register kv backend".to_string());
    }
    let kv = kv_plugins.first().and_then(|p| p.registrations.kv);
    // auth 键选式单 vtable 槽（auth 解耦）：cfg [auth] 声明但无 auth 插件 → fail fast
    // （§2 闸门，鉴权不许静默失守）；多 auth 插件注册冲突 → fail fast。
    let auth_plugins: Vec<&LoadedPlugin> = loaded
        .iter()
        .filter(|p| p.registrations.auth.is_some())
        .collect();
    if cfg.auth.is_some() && auth_plugins.is_empty() {
        return Err(
            "config declares [auth] but no auth plugin loaded (run `cargo xtask plugin auth`)"
                .to_string(),
        );
    }
    if auth_plugins.len() > 1 {
        return Err("plugins conflict: multiple plugins register auth guard".to_string());
    }
    let auth = auth_plugins.first().and_then(|p| p.registrations.auth);
    // mq 命名客户端（spec 2026-09-07）：收集所有提供 mq 轴的插件（名 + vtable）。
    // 多插件同 kind 冲突在 build_mq_registries 按段路由时报错（错误文案带 kind）。
    let mq: Vec<(String, &'static oj_plugin_ffi::MqVtable)> = loaded
        .iter()
        .filter_map(|p| {
            p.registrations
                .mq
                .map(|vt| (p.descriptor.name[..].to_string(), vt))
        })
        .collect();
    // mail 键选式单 vtable 槽（spec 2026-09-15）：多 mail 插件注册冲突 fail fast；
    // `smtp:` 段声明但插件未装 → 不在装配期硬失败（`app::build_mail_backend` 返回 None，
    // `mail.*` 调用报 "mail not configured" 并点名两种成因）。
    let mail_plugins: Vec<&LoadedPlugin> = loaded
        .iter()
        .filter(|p| p.registrations.mail.is_some())
        .collect();
    if mail_plugins.len() > 1 {
        return Err("plugins conflict: multiple plugins register mail backend".to_string());
    }
    let mail = mail_plugins.first().and_then(|p| p.registrations.mail);
    // ldap 键选式单 vtable 槽：多 ldap 插件注册冲突 fail fast；
    // `ldap:` 段声明但插件未装 → 不在装配期硬失败（`app::build_ldap_backend` 返回 None，
    // `ldap.*` 调用报 "ldap not configured"，与 mail 同语义）。
    let ldap_plugins: Vec<&LoadedPlugin> = loaded
        .iter()
        .filter(|p| p.registrations.ldap.is_some())
        .collect();
    if ldap_plugins.len() > 1 {
        return Err("plugins conflict: multiple plugins register ldap backend".to_string());
    }
    let ldap = ldap_plugins.first().and_then(|p| p.registrations.ldap);
    // 泛型轴：跨插件轴名冲突 fail-fast（与「不静默跳过」哲学一致）。
    // U-15：`mgmt.axes` 收编的轴**不进** `axis()` 公开面（特权旁路封堵，评审阻断①），
    // 单独归集给管理面注册表（`StableState.mgmt_axes`）。
    let mgmt_claimed = &cfg.mgmt.axes;
    // REQ-PREDICT（v0.1.145）：`predict.axis` 单值收编（预测引擎轴；不进公开面）。
    let predict_claimed = cfg.predict.axis.as_str();
    // REQ-HNSW（v0.1.159）：`vector.axis` 单值收编（向量后端轴；不进公开面）。
    let vector_claimed = cfg.vector.axis.as_str();
    // G2 评审必修（v0.1.145 收口）：重叠声明会让引擎轴静默归 mgmt——predict 网关
    // 反报 no_engine，而 mgmt.call 可零三闸（dataScope/consent/PREDICT 审计）触达
    // 引擎 = 合规旁路。装配期 fail-fast，与跨插件同名冲突同口径。
    if mgmt_claimed.iter().any(|a| a.as_str() == predict_claimed) {
        return Err(format!(
            "plugins conflict: predict.axis '{predict_claimed}' is also claimed by mgmt.axes — \
             the overlap would route the engine past the predict gateway (mgmt.call bypasses \
             the dataScope/consent/audit gates); remove it from one of the two"
        ));
    }
    // REQ-HNSW：vector.axis 与 mgmt.axes / predict.axis 重叠会让后端绕过 vector 网关
    // （collection 白名单 / 维度上限 / 进度审计）→ 装配期 fail-fast，同 predict 口径。
    if mgmt_claimed.iter().any(|a| a.as_str() == vector_claimed)
        || vector_claimed == predict_claimed
    {
        return Err(format!(
            "plugins conflict: vector.axis '{vector_claimed}' overlaps mgmt.axes or predict.axis — \
             the overlap would route the vector backend past the vector gateway (collection \
             whitelist / dimension caps / progress); remove it from one of the declarations"
        ));
    }
    if cfg.predict.timeout_ms == 0 {
        return Err(
            "predict.timeout_ms must be > 0 (0 would time out every engine call immediately)"
                .to_string(),
        );
    }
    {
        // 重复 grant id 会让网关 first-wins 静默取第一条（治理语义漂移）→ 装配期 fail-fast。
        let mut grant_ids = std::collections::HashSet::new();
        for g in &cfg.predict.policy.grants {
            if !grant_ids.insert(g.id.as_str()) {
                return Err(format!(
                    "predict.policy.grants: duplicate grant id '{}' (first-wins would silently \
                     shadow the rest; give each grant a unique id)",
                    g.id
                ));
            }
        }
    }
    let mut seen: HashMap<&str, &str> = HashMap::new();
    let mut generic = Vec::new();
    let mut mgmt_generic = Vec::new();
    let mut predict_generic = Vec::new();
    let mut vector_generic = Vec::new();
    // docs/19 S1（v0.1.156）：sheet 分发管道按泛型轴通道落地（globalThis.sheet →
    // op_axis_call("sheet") + 信封解包），generic 声明 sheet 不再是保留名拒载；改为
    // typed 槽与 generic 声明**互斥**——两者同现 = sheet 表面出现两个提供者（typed
    // 槽无分发管道，generic 才是权威通道），装配期 fail-fast。文案逐字冻结（api-manual 错误表）。
    let typed_sheet: Option<&str> = loaded.iter().find_map(|p| {
        if p.registrations.sheet.is_some() {
            Some(&p.descriptor.name[..])
        } else {
            None
        }
    });
    for p in loaded {
        for (axis, vt) in &p.generic_axes {
            if axis == "sheet" {
                if let Some(typed) = typed_sheet {
                    return Err(format!(
                        "[oj-plugin] '{}': axis 'sheet' is provided both by typed slot ('{typed}') \
                         and generic declaration — sheet dispatch rides the generic axis (docs/19); \
                         remove one of the two declarations",
                        &p.descriptor.name[..]
                    ));
                }
            }
            if let Some(prev) = seen.insert(axis, &p.descriptor.name[..]) {
                return Err(format!(
                    "plugins conflict: generic axis '{axis}' provided by both '{prev}' and '{}' \
                     (generic axes are single-provider per axis)",
                    &p.descriptor.name[..]
                ));
            }
            if mgmt_claimed.contains(axis) {
                mgmt_generic.push((axis.clone(), p.descriptor.name[..].to_string(), *vt));
            } else if axis == predict_claimed {
                predict_generic.push((axis.clone(), p.descriptor.name[..].to_string(), *vt));
            } else if axis == vector_claimed {
                vector_generic.push((axis.clone(), p.descriptor.name[..].to_string(), *vt));
            } else {
                // 大小写不敏感撞 predict 轴名（如 "Predict"）：精确匹配不命中收编，
                // 该轴会落公开面 axis()——提示而非拦截（契约要求轴名 = predict.axis）。
                if axis.eq_ignore_ascii_case(predict_claimed) && !predict_claimed.is_empty() {
                    eprintln!(
                        "WARN: generic axis '{axis}' differs from predict.axis '{predict_claimed}' \
                         only by case and will stay on the public axis() surface"
                    );
                }
                generic.push((axis.clone(), p.descriptor.name[..].to_string(), *vt));
            }
        }
    }
    if !cfg.predict.policy.allowed_sources.is_empty()
        && predict_generic.is_empty()
        && !loaded.is_empty()
    {
        // fail-closed 语义正确（首调即 no_engine），仅按 audit 段同款给装配期提示。
        eprintln!(
            "WARN: predict.policy is configured but no plugin provides the '{}' axis — \
             predict.run will reject with 'not assembled'",
            cfg.predict.axis
        );
    }
    Ok(Registries {
        es,
        dbs,
        blob,
        bus,
        kv,
        auth,
        mq,
        mail,
        ldap,
        generic,
        mgmt_generic,
        predict_generic,
        vector_generic,
    })
}

/// 装配后顶层 Value 中未被任何已加载插件消费的段（config key 或 plugins:<name> 非空）。
/// top 是全量 mapping，但宿主已知段恒不算 unconsumed（host 自己消费）——只面向未知段。
pub(crate) fn unconsumed_sections(
    top: &serde_json::Value,
    cfg: &Config,
    loaded: &[LoadedPlugin],
) -> Vec<String> {
    let consumed: std::collections::HashSet<&str> = loaded
        .iter()
        .filter_map(|p| p.config_key.as_deref())
        .chain(
            cfg.plugins
                .iter()
                .filter(|(_, v)| v.as_object().is_some_and(|o| !o.is_empty()))
                .map(|(k, _)| k.as_str()),
        )
        .collect();
    top.as_object()
        .map(|m| {
            m.keys()
                .filter(|k| {
                    !config::known_top_level_keys().contains(&k.as_str()) // 宿主已知段不算
                        && !consumed.contains(k.as_str())
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// spec §5 全流程：解析 plugins_dir → 严格（plugins map 键）/缺省扫描 → 逐个加载校验
/// → 身份核对 → semver 对照 → 注册（插件先于内置）→ 内置后端注册。
/// 空 map/目录不存在/为空 → 扫描模式零插件（仅内置后端，不报错，除非 §2 闸门触发）。
///
/// 返回 (自省清单, loaded 插件体)：loaded 供 `assemble_ojinfo` 取 config_key
/// （unconsumed 段诊断）——JS ojInfo() 与 CLI 共用同一装配面。
pub async fn assemble_plugins(
    cfg: &Config,
    top: &serde_json::Value,
    config_dir: &Path,
    registries: &mut Registries,
    es_profile: Option<&str>,
    // quiet=true 不打 T13 启动能力位横幅（oj exec 等一次性进程，横幅是噪音）。
    quiet: bool,
) -> Result<(Vec<PluginInfo>, Vec<LoadedPlugin>), String> {
    // A5：mail 双配置源（`smtp:` 与 `plugins.mail` 皆非空）是配置错误 → 装配期 fail-fast
    // （`plugin_cfg` 会让非空 `plugins.mail` 静默胜出，运维改 `smtp:` 会「改了不生效」）。
    check_mail_cfg_sources(cfg)?;
    check_ldap_cfg_sources(cfg)?;
    // es profile 预校验：给定了 `--es` 但 `cfg.es` 无此 profile → fail-fast（列出可用 profile）。
    if let Some(p) = es_profile {
        if !cfg.es.contains_key(p) {
            let mut keys: Vec<&str> = cfg.es.keys().map(|s| s.as_str()).collect();
            keys.sort_unstable();
            return Err(format!(
                "--es profile '{p}' not declared (available es profiles: {keys:?})"
            ));
        }
    }
    let dir = resolve_plugins_dir(config_dir, cfg.plugins_dir.as_deref())
        .map_err(|e| format!("plugins dir: {e}"))?;
    let host = host_context();
    // 三级解析：passthrough（plugins:<name> 非空）→ 插件自报 config key 查全量顶层段
    // → 按名遗留臂（es/auth/mail/ldap）。config_key 由 load_one init 前探测（T3）传入。
    let cfg_for = |name: &str, config_key: Option<&str>| -> String {
        plugin_cfg(cfg, top, name, config_key, es_profile)
            .unwrap_or_else(|e| panic!("plugin_cfg: {e}"))
    };
    let loaded = match dir {
        Some(dir) if !cfg.plugins.is_empty() => {
            // 严格模式（spec「plugins: 统一语义」）：map 键即清单——只装配列出的插件；
            // 键由 HashMap 保证唯一（旧 list 去重闸门随类型收编）。缺文件/校验失败 → fail fast。
            // 键序先按名字排序：HashMap 遍历序逐进程漂移，装配结果/GET {base}/plugins
            // 输出会随之不稳。
            let mut entries: Vec<PluginManifestEntry> = cfg
                .plugins
                .keys()
                .map(|name| PluginManifestEntry {
                    name: name.clone(),
                    semver_pin: None,
                })
                .collect();
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            load_manifest(&dir, &entries, host, &cfg_for)
                .map_err(|e| format!("plugins manifest: {e}"))?
        }
        Some(dir) => {
            // 缺省扫描：目录为空 → 零插件；扫描到损坏插件 → fail fast（不静默跳过）。
            // cfg_for 同样传入：cfg 键 = 文件 stem（auth/es 等按名注入真实 cfg，
            // 其余插件得 "{}"），与清单模式同一取值路径。
            load_scanned(&dir, host, &cfg_for).map_err(|e| format!("plugins scan: {e}"))?
        }
        None => Vec::new(),
    };
    *registries = build_registries(cfg, &loaded)?;
    let unused = unconsumed_sections(top, cfg, &loaded);
    if !unused.is_empty() {
        eprintln!("[oj-serve] unconsumed config sections: {unused:?} (typo? or plugin not loaded)");
    }
    // T13 启动能力位一览：宿主 ABI + 每插件 abi/fingerprint/caps（caps 仅 db 轴插件有）。
    if !quiet {
        eprintln!(
            "[oj-serve] host ABI_VERSION = {}",
            oj_plugin_ffi::ABI_VERSION
        );
        for p in &loaded {
            eprintln!("{}", plugin_banner_line(p));
        }
    }
    Ok((loaded.iter().map(PluginInfo::from).collect(), loaded))
}

/// T13：单个插件的启动横幅行。抽成独立函数以便单测断言 caps 串（无需真装配）。
pub(crate) fn plugin_banner_line(p: &only_js::bridge::plugin_loader::LoadedPlugin) -> String {
    let caps = p
        .caps
        .as_ref()
        .map(|c| format!(" | caps: {}", c.summary()))
        .unwrap_or_default();
    format!(
        "[oj-serve] plugin {} abi={} fp={}{}",
        &p.descriptor.name[..],
        p.descriptor.abi_version,
        &p.descriptor.fingerprint[..],
        caps
    )
}
