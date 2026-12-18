#![allow(clippy::needless_borrow)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use only_js::config::{self, Config};
use serve::CertificateStatus;
use serve::certificate::load_certificate_at;
use serve::certificate_watcher::{SharedCertStatus, SharedCertValidUntil};
use serve::routes;

/// `server.html_meta_handler`（v0.1.25）装配期校验：必须命中**某个 api 挂载**路由表里的
/// 一个 **GET** 路由（v0.1.58 多挂载：按 handler 前缀定表；不在任何前缀下 → 报错）。
///
/// fail-fast 而非启动后 WARN：配错的后果（页面 meta 没注入）只在爬虫/IM 预览侧可见，
/// 业务页面自己看不出来——留给运行期的告警等于让配置撒谎。
/// `server.static` → serve 侧选项（v0.1.116 OJ-9/10）。装配期 fail-fast：quality/level
/// 越界、policy 非法；cache_dir 三态解析（未配置=config_dir/compress-cache、显式 ""=关、
/// 其余相对 → 相对 config_dir，`logs_dir` 同款）。compression=false → layer None（关）。
pub(super) fn static_opts_of(
    sc: &config::StaticConf,
    config_dir: &std::path::Path,
) -> Result<(Option<serve::StaticLayerOpts>, serve::CachePolicy), String> {
    let policy = match sc.web_cache_policy.as_str() {
        "auto" => serve::CachePolicy::Auto,
        "none" => serve::CachePolicy::None_,
        other => {
            return Err(format!(
                "server.static.web_cache_policy: {other:?} 非法（合法 auto|none）"
            ));
        }
    };
    if !sc.compression {
        return Ok((None, policy));
    }
    if !(1..=11).contains(&sc.brotli_quality) {
        return Err(format!(
            "server.static.brotli_quality: {} 越界（合法 1..=11）",
            sc.brotli_quality
        ));
    }
    if !(1..=9).contains(&sc.gzip_level) {
        return Err(format!(
            "server.static.gzip_level: {} 越界（合法 1..=9）",
            sc.gzip_level
        ));
    }
    let cache_dir = match &sc.compress_cache_dir {
        None => Some(config_dir.join("compress-cache")),
        Some(s) if s.is_empty() => None,
        Some(rel) => {
            let p = std::path::Path::new(rel);
            Some(config_dir.join(p))
        }
    };
    if let Some(d) = &cache_dir {
        if let Err(e) = std::fs::create_dir_all(d) {
            // 不 panic：运行期写缓存时 fail-open（T4 仓库层回退纯内存直压）。
            eprintln!(
                "warn: server.static.compress_cache_dir 创建失败（{e}）：{}——将回退纯内存直压",
                d.display()
            );
        }
        // v0.1.119 分层：把旧版平铺键文件迁入 <2hex>/ 子目录（静默 fail-open）。
        serve::static_files::migrate_flat_cache(d);
    }
    Ok((
        Some(serve::StaticLayerOpts {
            compress_min_length: sc.compress_min_length,
            compress_types: if sc.compress_types.is_empty() {
                None
            } else {
                Some(
                    sc.compress_types
                        .iter()
                        .map(|s| s.to_ascii_lowercase())
                        .collect(),
                )
            },
            brotli_quality: sc.brotli_quality,
            gzip_level: sc.gzip_level,
            cache_dir,
        }),
        policy,
    ))
}

pub(super) fn validate_html_meta_handler(
    cfg: &Config,
    tables: &[(String, routes::RouteTable)],
) -> Result<(), String> {
    let Some(h) = cfg.server.html_meta_handler.as_deref() else {
        return Ok(());
    };
    let norm = routes::normalize(h)
        .ok_or_else(|| format!("server.html_meta_handler: {h:?} 不是合法路径（须以 / 开头）"))?;
    let under = |p: &str| {
        let p = p.trim_end_matches('/');
        p.is_empty() || norm == p || norm.starts_with(&format!("{p}/"))
    };
    for (prefix, table) in tables {
        if !under(prefix) {
            continue;
        }
        return match table.lookup(&norm, "GET") {
            routes::Lookup::Hit { .. } => Ok(()),
            routes::Lookup::Conflict(m) => {
                Err(format!("server.html_meta_handler: {h:?} 路由冲突：{m}"))
            }
            routes::Lookup::MethodNotAllowed => Err(format!(
                "server.html_meta_handler: {h:?} 未映射 GET 方法（meta handler 只能是 GET）"
            )),
            routes::Lookup::NotFound => Err(format!(
                "server.html_meta_handler: {h:?} 不在路由表（拼错了？）"
            )),
        };
    }
    Err(format!(
        "server.html_meta_handler: {h:?} 不在任何 api 挂载前缀下（挂载前缀：{:?}）",
        tables.iter().map(|(p, _)| p).collect::<Vec<_>>()
    ))
}

/// 静态目录绝对化 + canonicalize（缺失/非目录 → fail-fast）。
pub(super) fn static_dir(config_dir: &Path, r: &str) -> Result<PathBuf, String> {
    let p = Path::new(r);
    let p = if p.is_absolute() {
        p.to_path_buf()
    } else {
        config_dir.join(p)
    };
    p.canonicalize()
        .map_err(|e| format!("挂载目录 {}: {e}", p.display()))
}

/// 装配期挂载（[`resolve_mounts`] 产物，v0.1.58）：前缀已归一（首斜杠、无尾斜杠、
/// `/` 允许），目录已 canonicalize，api 逐条目 dev/release 判定。**声明序保留**
/// （primary = 第一条 api 挂载）；最长前缀排序归 `serve::app()` 独家负责。
#[derive(Debug)]
pub struct ResolvedMount {
    pub prefix: String,
    pub kind: ResolvedMountKind,
}

#[derive(Debug)]
pub enum ResolvedMountKind {
    /// api 挂载：服务该目录下的模块路由；`ts` = 逐条目 `is_release` 取反（目录即模式）。
    Api { dir: PathBuf, ts: bool },
    /// web 挂载：静态站点；`spa` = 显式 `spa: true`（默认 false）。
    Web {
        root: PathBuf,
        headers: Vec<(String, String)>,
        spa: bool,
    },
}

impl ResolvedMountKind {
    pub fn api(&self) -> Option<(&Path, bool)> {
        match self {
            ResolvedMountKind::Api { dir, ts } => Some((dir, *ts)),
            _ => None,
        }
    }
}

/// 有效挂载表（装配，v0.1.58 规则 4）：`cfg.mounts` 逐条目 → 前缀经
/// `resolve_app_prefix` 归一（同 prefix **同类**重复 → Err；api+web 配对合法，后续
/// 内联）；目录相对 config_dir 绝对化 + canonicalize（缺失 fail-fast）；api 条目
/// 逐条目 `is_release` 判 dev/release。允许根 `/`（api 路由 `/<module>`，内建
/// `/health`/`/plugins`/`/blob/{key}`）。结构规则 1/2 已在 config 层校验。
pub(crate) fn resolve_mounts(
    cfg: &Config,
    config_dir: &Path,
) -> Result<Vec<ResolvedMount>, String> {
    resolve_mount_list(&cfg.mounts, config_dir)
}

/// 同 [`resolve_mounts`]，但直接吃挂载切片——调用方需要先过滤/改写挂载清单
/// （如锁快照排除 URL api 挂载）时免造整个 `Config`。
pub(crate) fn resolve_mount_list(
    mounts: &[config::MountConf],
    config_dir: &Path,
) -> Result<Vec<ResolvedMount>, String> {
    let mut out = Vec::new();
    let mut seen: Vec<(String, bool)> = Vec::new(); // (归一 prefix, is_api)
    for (i, m) in mounts.iter().enumerate() {
        let p = crate::serve_cmd::resolve_app_prefix(&m.prefix)
            .map_err(|e| format!("mounts[{i}]: prefix {:?}: {e}", m.prefix))?;
        let is_api = m.api.is_some();
        if seen.iter().any(|(q, a)| *q == p && *a == is_api) {
            let kind = if is_api { "api" } else { "web" };
            return Err(format!("mounts[{i}]: duplicate {kind} mount prefix {p:?}"));
        }
        seen.push((p.clone(), is_api));
        match (&m.api, &m.web) {
            (Some(api), None) => {
                let (dir, ts) = if config::is_http_url(api) {
                    // URL 形态：装配期拉取并物化到内容寻址缓存，release 语义服务。
                    // 校验层（validate_mounts）已保证此处 sha256 必存在且为 64 hex。
                    let sha = m.sha256.as_deref().ok_or_else(|| {
                        format!("mounts[{i}]: URL api requires sha256 integrity anchor")
                    })?;
                    let cache_root = match &m.cache {
                        Some(c) => {
                            let p = Path::new(c);
                            if p.is_absolute() {
                                p.to_path_buf()
                            } else {
                                config_dir.join(p)
                            }
                        }
                        None => config_dir.join(".oj-cache"),
                    };
                    let dir = crate::mount_fetch::materialize(api, sha, &cache_root)
                        .map_err(|e| format!("mounts[{i}]: {e}"))?;
                    let ts = !crate::serve_cmd::is_release(&dir);
                    (dir, ts)
                } else {
                    let dir =
                        static_dir(config_dir, api).map_err(|e| format!("mounts[{i}]: {e}"))?;
                    let ts = !crate::serve_cmd::is_release(&dir);
                    (dir, ts)
                };
                out.push(ResolvedMount {
                    prefix: p,
                    kind: ResolvedMountKind::Api { dir, ts },
                });
            }
            (None, Some(web)) => {
                let root = static_dir(config_dir, web).map_err(|e| format!("mounts[{i}]: {e}"))?;
                out.push(ResolvedMount {
                    prefix: p,
                    kind: ResolvedMountKind::Web {
                        root,
                        headers: m
                            .headers
                            .iter()
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect(),
                        spa: m.spa.unwrap_or(false),
                    },
                });
            }
            _ => {
                return Err(format!(
                    "mounts[{i}]: exactly one of `api` or `web` is required"
                ));
            }
        }
    }
    Ok(out)
}

/// 证书加载 + 校验 + 热加载 watcher（装配第 21 步）。启动期 `Expired`（宽限已过）→ 拒启；
/// `Grace` 只告警；运行中过期由 watcher 切状态（handle 内仅限制 GET），服务不中断。
pub(super) fn load_cert_with_watcher(
    cfg: &Config,
    config_dir: &Path,
) -> Result<(SharedCertStatus, SharedCertValidUntil), String> {
    let (status, valid_until) = load_certificate_at(&cfg.server, config_dir)?;
    match &status {
        CertificateStatus::Expired => {
            // 证书过期且宽限结束属启动期致命配置错误：硬断言中止，而非打一条可被误读为
            // 「运行时可恢复 ERROR」的日志（服务本就不应启动）。消息含 "certificate" 便于
            // 集成测试与运维从 panic 载荷快速定位。
            panic!("certificate has expired and grace period elapsed — service will not start");
        }
        CertificateStatus::Grace { remaining_secs } => {
            tracing::warn!(
                "certificate expired, {} days grace period remaining — service starting",
                remaining_secs / 86_400
            );
        }
        CertificateStatus::Valid => {
            tracing::info!("certificate loaded: valid");
        }
    }
    let cert_status: SharedCertStatus = Arc::new(RwLock::new(status));
    let cert_valid_until: SharedCertValidUntil = Arc::new(RwLock::new(valid_until));
    // 热加载：证书/公钥文件被覆盖即原子更新状态（事件驱动，不轮询）。
    // 进程级单例：热更每代 `from_config` 不重复起 watcher 线程（避免线程/inotify fd 累积）。
    serve::certificate_watcher::ensure_watcher(
        cert_status.clone(),
        cert_valid_until.clone(),
        &cfg.server,
        config_dir,
    );
    Ok((cert_status, cert_valid_until))
}
