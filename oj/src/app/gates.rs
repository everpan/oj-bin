#![allow(clippy::needless_borrow)]

use only_js::bridge::SqlGuard;
use only_js::config::{self, Config};
use serve::routes;

/// 表归属守卫模式（§5.3，装配第 10 步）：`warn`（默认，违规仅告警）| `deny`（违规拒绝）；
/// 非法值 fail-fast。
pub(crate) fn ownership_deny_of(cfg: &Config) -> Result<bool, String> {
    match cfg.server.ownership_guard.as_deref() {
        None | Some("warn") => Ok(false),
        Some("deny") => Ok(true),
        Some(other) => Err(format!(
            "server.ownership_guard: illegal value {other:?} (warn|deny)"
        )),
    }
}

/// 多租户 SQL 防护模式（tenant.sql_guard）：enable=false 而 guard 非 Off → warn
/// （防误以为已防护）；非法值已在 config 反序列化期 fail-fast。
pub(crate) fn sql_guard_of(cfg: &Config) -> SqlGuard {
    let g = cfg.tenant.sql_guard;
    if !cfg.tenant.enable && g != SqlGuard::Off {
        eprintln!(
            "warn: tenant.sql_guard {g:?} 生效中但 tenant.enable=false \
             （http.tenantId 恒为 None，防护形同虚设）"
        );
    }
    g
}

/// MCP 元工具保留名扫描（spec 2026-11-12；2026-11-13 上游需求收窄）：逐挂载
/// generate → spec_to_tools → **modules 白名单裁剪（与请求期 tools_for 同一份
/// 共享实现）** → check_reserved_names；**生成/spec 缺陷不升级为拒启**——warn
/// 留痕并跳过该挂载（其 /mcp 请求期 -32603 的既有行为不变，REST 不受影响）；
/// 只有「裁剪后的实际暴露集里净化名恰为元工具保留名」才拒启（fail-fast 意图
/// 收窄到保留名本身：被白名单排除的模块不参与校验——不暴露就不该阻断启动）。
pub(crate) fn scan_reserved_tool_names(
    tables: &[(String, routes::RouteTable)],
    modules: Option<&Vec<String>>,
) -> Result<(), String> {
    for (prefix, table) in tables {
        let spec = match serve::openapi::generate(table, prefix) {
            Ok(s) => s,
            Err(e) => {
                eprintln!(
                    "warn: mcp reserved-name scan skipped for mount {prefix}: \
                     catalog generation failed ({e})——该挂载 /mcp 维持请求期报错，与既有行为一致"
                );
                continue;
            }
        };
        let tools = match serve::mcp::spec_to_tools(&spec) {
            Ok(t) => t,
            Err(e) => {
                eprintln!(
                    "warn: mcp reserved-name scan skipped for mount {prefix}: spec_to_tools failed ({e})"
                );
                continue;
            }
        };
        serve::mcp::check_reserved_names(&serve::mcp::apply_modules_filter(tools, modules))?;
    }
    Ok(())
}

/// 迁移门禁取值（§4.6，装配与 HTTP 层共用）：dev（ts）默认 auto，release 默认 verify；
/// `migrate_on_start: off` 为逃生门；非法值在 HTTP 层 match 处 fail-fast。
pub(crate) fn migrate_gate_of(cfg: &Config, ts: bool) -> &str {
    cfg.server
        .migrate_on_start
        .as_deref()
        .unwrap_or(if ts { "auto" } else { "verify" })
}

/// `base` = blob 下载 URL 前缀（local driver 的 `LocalBlob::named` 烘焙进注册表）：
/// server 传 CLI 解析值（`-b` 覆盖 > `server.api_prefix`），保持路由表与 blob URL
/// 同源不分裂；exec 无 CLI 覆盖，传 config 派生值。
/// U-18 批 T1.2：`server.route_timeouts` 装配期校验（fail-fast）。
/// 规则：pattern 含 `{`/`}` → 拒（运行期比对真实请求路径，`{param}` 永不出现，允许即静默
/// 无保护）；用 [`serve::path_matches`] 对全部已注册路由 pattern 试匹配，命中 0 条 → 拒并
/// 点名 pattern 与路由数。匹配集 = 各 api 挂载路由表全键（保留路径 /health、/plugins 与 WS
/// 挂载不经 run_route、不消费 route_timeouts，天然不在集合内——只命中它们的配置会被拒）。
pub(crate) fn validate_route_timeouts(
    patterns: &[String],
    route_keys: &[String],
) -> Result<(), String> {
    for p in patterns {
        if p.contains('{') || p.contains('}') {
            return Err(format!(
                "server.route_timeouts: pattern '{p}' contains a '{{param}}' segment — \
                 route_timeouts matches real request paths, so such a pattern can never fire; \
                 use '*' (one segment) or '**' (multi-segment) instead"
            ));
        }
        let hit = route_keys
            .iter()
            .any(|k| serve::path_matches(std::slice::from_ref(p), k));
        if !hit {
            return Err(format!(
                "server.route_timeouts: pattern '{p}' matches none of {} registered routes — \
                 refusing to start with a timeout rule that can never apply (reserved /health, \
                 /plugins and WS mounts are not covered either)",
                route_keys.len()
            ));
        }
    }
    Ok(())
}

/// MCP/RPC 装配防线（spec 2026-10-30 R7/R9 + v0.1.110 终审）：`enabled` 且未装配
/// auth 插件且未显式 `allow_anonymous` → 拒启。否则端点匿名暴露全路由的机器可读
/// 目录 + 调用面，比业务路由自身的暴露面更糟（机器可枚举、广告化）。两端口径
/// 必须一致：/rpc 与 /mcp 共用执行链，暴露面相同。
pub(crate) fn validate_mcp_gate(
    gate: &impl GateLike,
    what: &str,
    auth_present: bool,
) -> Result<(), String> {
    if gate.enabled() && !auth_present && !gate.allow_anonymous() {
        return Err(format!(
            "server.{what}.enabled requires an auth plugin (oj-auth) — refusing to expose a \
             machine-readable route catalog anonymously; set server.{what}.allow_anonymous: true \
             to override explicitly"
        ));
    }
    Ok(())
}

/// McpCfg/RpcCfg 的门控公共形状（避免为两条配置各写一份校验）。
pub(crate) trait GateLike {
    fn enabled(&self) -> bool;
    fn allow_anonymous(&self) -> bool;
}

impl GateLike for config::McpCfg {
    fn enabled(&self) -> bool {
        self.enabled
    }
    fn allow_anonymous(&self) -> bool {
        self.allow_anonymous
    }
}

impl GateLike for config::RpcCfg {
    fn enabled(&self) -> bool {
        self.enabled
    }
    fn allow_anonymous(&self) -> bool {
        self.allow_anonymous
    }
}

/// rooms_cluster 的 KV 后端判据：目标 redis profile 是否真的配置了。
///
/// 不能用 `registries.kv.is_some()`（那只是插件加载态）：本门禁之前的 `connect_kv`
/// 已把「redis 未配置」回落成内置 InMemoryKV——插件在位但 cfg.redis 没配目标
/// profile 时，真实后端仍是进程本地锁/CAS，跨实例协调会假成功（评审 finding）。
/// 反过来，配置存在却无 kv 插件会更早在 `connect_kv` fail-fast，故此处只需看配置。
pub(crate) fn kv_is_distributed(cfg: &Config, redis_key: &str) -> bool {
    cfg.redis.contains_key(redis_key)
}

#[allow(clippy::too_many_arguments)]
/// rooms_cluster 装配门禁（REF-04，v0.1.140）：两个「假集群」悬崖——本地 broker 中继
/// 永远出不了进程；内存 KV 的 lock/CAS 进程本地，跨实例协调假成功。缺一启动拒绝，
/// 错误信息点名条件 + 修法 + 单实例提示（供 `rooms_cluster_gate` 单测断言文案）。
pub(crate) fn rooms_cluster_gate(
    broker_kind: &str,
    kv_backed_by_redis: bool,
) -> Result<(), String> {
    if broker_kind == "local" {
        return Err(
            "ws.rooms_cluster: broker is the in-process Bus — the relay would never \
             reach another instance\n  下一步：配置 broker.kind（kafka|rabbitmq，需装对应 \
             插件）；单实例部署不应开启此旗"
                .to_string(),
        );
    }
    if !kv_backed_by_redis {
        return Err(
            "ws.rooms_cluster: kv is the builtin InMemoryKV — its lock/CAS are \
             process-local, cross-instance coordination would fake-succeed\n  下一步：\
             配置 redis.default（oj-kv-redis 插件）+ broker.kind；单实例部署不应开启此旗"
                .to_string(),
        );
    }
    Ok(())
}
