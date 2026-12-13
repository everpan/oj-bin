//! oj 配置（cli2.md 预案 schema）：server(host/port/app_path) + db/redis 的 URL 风格 DSN map。
//! 旧三层 env 叠加已删（预案即单文件）。

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 配置字段反序列化辅助：把「缺失」与「显式 null（如 `redis:` 这样的空键）」都落回 `T::default()`。
///
/// serde 的 `#[serde(default)]` 只覆盖「键不存在」；键存在却为 YAML null 时仍会报
/// `invalid type: unit value, expected a map`。`Option::<T>::deserialize` 对「缺失」与
/// 「null」都解为 `None`，故本函数对二者一视同仁，统一回退默认值——`db:` / `redis:` /
/// `plugins:` 等空键可直接留空，不必写成 `{}`。
fn null_as_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de> + Default,
{
    // `Option::<T>` 对 YAML null 解为 `None`（→ 默认值）；对**真实类型错误**
    // （如 `redis: foo` 标量）仍透传原错，不静默吞掉误配置。`?` 保证错误上浮。
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

/// 单对象或命名 map 兼容反序列化：旧写法（`es: { endpoint }` / `broker: { kind: kafka }`）
/// 自动包成 `{ default: {...} }`；新写法（`es: { default: {...}, other: {...} }`）原样保留；
/// 键缺失或显式 null → 空 map。用于把单例段平滑升级为命名多源 map（CLI `--es`/`--broker` 选源）。
fn single_or_named_map<'de, D, T>(d: D) -> Result<HashMap<String, T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum OneOrMap<T> {
        Single(T),
        Map(HashMap<String, T>),
    }
    let opt = Option::<OneOrMap<T>>::deserialize(d)?;
    Ok(match opt {
        None => HashMap::new(),
        Some(OneOrMap::Single(s)) => HashMap::from([("default".to_string(), s)]),
        Some(OneOrMap::Map(m)) => m,
    })
}

/// `es:` 段：单对象 → `{ default }`，命名 map 原样，缺失/null → 空。
fn es_or_default_map<'de, D>(d: D) -> Result<HashMap<String, EsCfg>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    single_or_named_map(d)
}

/// `broker:` 段：单对象 → `{ default }`，命名 map 原样，缺失/null → 空。
fn broker_or_default_map<'de, D>(d: D) -> Result<HashMap<String, BrokerCfg>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    single_or_named_map(d)
}

/// 挂载条目（v0.1.58，顶层 `mounts:` 扁平挂载表）：一行 = 一个 URL 前缀 + 一个目录。
/// `api`/`web` 恰好其一（校验见 [`validate_mounts`]）；`prefix` 归一化见
/// serve_cmd::resolve_app_prefix（首斜杠、无尾斜杠、`/` 允许）；api/web 目录相对
/// config 目录（CLI 折叠进来的条目已按 CWD 预绝对化）。
/// `headers` 用 BTreeMap 保证输出定序（serve 端转 `Vec<(String,String)>`）。
#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Default)]
pub struct MountConf {
    pub prefix: String,
    /// api 挂载：服务该目录下的模块路由（src 源码树或 oj build 产物 dist）。
    /// 亦支持 http(s):// URL（远程 dist 根 tarball），此时须配 `sha256` 完整性锚。
    #[serde(default)]
    pub api: Option<String>,
    /// web 挂载：静态站点根目录；`spa: true` 显式开启 SPA 深链接回落（默认 false，
    /// 继承 v0.1.20「静默 404→200 掩盖错配」的立论）。web 仅支持本地目录，不接受 URL。
    #[serde(default)]
    pub web: Option<String>,
    #[serde(default)]
    pub spa: Option<bool>,
    /// 该站点的自定义响应头（v0.1.30 语义沿用，如 CSP）：覆盖 `server.response_headers`
    /// 里同名的全局头；框架自有头（Content-Type/Content-Length 等）永远优先。
    #[serde(default)]
    pub headers: std::collections::BTreeMap<String, String>,
    /// URL api mount 专用：完整性锚（64 hex）。声明值与下载内容 sha256 不符即拒启。
    /// 本地目录 mount 不得配置（配置即误用，校验报错）。
    #[serde(default)]
    pub sha256: Option<String>,
    /// URL api mount 专用：内容寻址缓存根（相对 config_dir）；缺省 `<config_dir>/.oj-cache`。
    /// 本地目录 mount 不得配置。
    #[serde(default)]
    pub cache: Option<String>,
}

/// 是否 http/https URL：含 `://` 且 scheme 为 http/https（大小写不敏感）。
/// 不含 `://` 一律判本地——Windows `C:\\dist` / `c:/dist` 均无 `://`，不误伤；
/// 仅 `Url::parse` 会把 `c:/dist` 误判 scheme=c，故先查字面 `://` 再校验 scheme。
pub fn is_http_url(s: &str) -> bool {
    let Some(idx) = s.find("://") else {
        return false;
    };
    let scheme = s[..idx].to_ascii_lowercase();
    scheme == "http" || scheme == "https"
}

/// 校验 sha256 十六进制串：长度 64 且全为 ASCII 十六进制数字。
fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// v0.1.58 删除的旧站点键（`server.*`）：出现即报错并输出迁移后的 `mounts:` YAML
/// （见 `load_with_extra` 的 `detect_legacy_server_keys`，绝不静默迁移）。
pub const LEGACY_SITE_KEYS: &[&str] = &[
    "app_path",
    "app_prefix",
    "static_sites",
    "api_prefix",
    "base",
    "app_spa_fallback",
];

/// 路由级 timeout 覆盖（v0.1.30，`server.route_timeouts`）：pattern 段语义与
/// tenant anonymous_paths 相同（字面 / `*` 恰好一段 / `**` 跨段），按声明顺序
/// 首个命中生效；命中请求的 handler 超时用它替换全局 `server.timeout`（408 语义不变）。
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct RouteTimeoutConf {
    pub pattern: String,
    /// 时长字符串（如 "5m"），parse_duration 解析；装配期解析失败 fail-fast。
    pub timeout: String,
}

/// MCP 端点配置（spec 2026-10-30，R7/R8/R9）：`server.mcp` 段存在且
/// `enabled: true` → 挂 `{base}/mcp`（streamable HTTP，stateless 子集）。
#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Default)]
pub struct McpCfg {
    /// 缺省 false：tool 枚举面默认不外露。
    #[serde(default)]
    pub enabled: bool,
    /// 模块/tag 白名单（R9 fail-closed）：Some 时仅保留 tags 与名单有交集的 tool，
    /// 无 tags 的路由排除，名单匹配不到任何模块 → **空列表**（不得回落全集）。
    /// None = 不过滤。
    #[serde(default)]
    pub modules: Option<Vec<String>>,
    /// 显式允许无 auth 插件时暴露（默认 fail-fast：enabled && auth 未装配 → 拒启）。
    #[serde(default)]
    pub allow_anonymous: bool,
    /// 代操作遮蔽（spec 2026-11-11 P3）：true = claims.act 存在的会话拒 delete
    /// （403 "destructive tools are masked for delegated sessions"）。缺省 false
    /// （零行为变化；标注「推荐开启」的运营选项）。
    #[serde(default)]
    pub act_mask_destructive: bool,
    /// tools/list 呈现模式（spec 2026-11-12，L1/L2）：缺省 None = flat（现行为
    /// 零破坏）；grouped = 附 `_meta` 模块分组；routed = 只出 oj_search_tools /
    /// oj_list_groups 元工具 + 调用面按需检索。镜像枚举（root crate 不依赖
    /// serve），装配层转 serve::mcp::ExposeMode。
    #[serde(default)]
    pub expose: Option<ExposeCfg>,
}

/// `server.mcp.expose` 镜像枚举（root crate 不能依赖 serve；`#[serde(rename_all
/// = "lowercase")]` 词表 flat/grouped/routed，非法值 parse 期 fail-fast）。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ExposeCfg {
    #[default]
    Flat,
    Grouped,
    Routed,
}

/// 裸 JSON-RPC 2.0 端点（spec 2026-10-30）：`server.rpc.enabled: true` → 挂
/// `{base}/rpc`（method = operationId，与 MCP 解耦的独立门）。
/// v0.1.110 终审 major：与 mcp 同口径的 auth fail-fast（enabled 而无 auth 插件
/// 且未显式 allow_anonymous → 拒启）——/rpc 与 /mcp 共用执行链，暴露面相同，
/// 门控口径不得一严一宽。
#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Default)]
pub struct RpcCfg {
    #[serde(default)]
    pub enabled: bool,
    /// 显式允许无 auth 插件时暴露（默认 false：enabled && auth 未装配 → 拒启）。
    #[serde(default)]
    pub allow_anonymous: bool,
}

/// web 静态层压缩与默认缓存策略（v0.1.116 OJ-9/10，`server.static:` 子段）。
/// 值校验（quality 范围 / policy 枚举 / cache_dir 路径解析）在装配层 fail-fast——
/// config 层只存原文。
#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct StaticConf {
    /// 静态压缩总开关：false = 不协商不压缩（连 Vary 也不加，逐字节同 v0.1.115）。
    pub compression: bool,
    /// 压缩最小体积（字节）；小于该长度原样出。
    pub compress_min_length: u64,
    /// 可压缩扩展名**全量替换**内置集；空 = 内置集（见 serve 侧 COMPRESS_BUILTIN；
    /// 硬排除地板集图片/pdf/woff2 列了也不压）。
    pub compress_types: Vec<String>,
    /// brotli 质量档（1..=11），默认 5——过高会拉长首压延迟（CPU 尖峰防线之一）。
    pub brotli_quality: u8,
    /// gzip level（1..=9），默认 6。
    pub gzip_level: u8,
    /// 压缩缓存目录**三态**：未配置（Default `None`）= `<config_dir>/compress-cache`；
    /// 显式 `""` = 关闭落盘（纯内存直压）；其余 = 目录路径（相对 → 相对 config 目录，
    /// `logs_dir` 同款）。目录内容是派生数据，可整目录删除。
    pub compress_cache_dir: Option<String>,
    /// web 挂载默认缓存策略：`auto`（默认，哈希→immutable / 其余→no-cache）| `none`
    /// （不加任何 Cache-Control，v0.1.115 行为）。
    pub web_cache_policy: String,
}

impl Default for StaticConf {
    fn default() -> Self {
        Self {
            compression: true,
            compress_min_length: 1024,
            compress_types: Vec::new(),
            brotli_quality: 5,
            gzip_level: 6,
            compress_cache_dir: None,
            web_cache_policy: "auto".to_string(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ServerCfg {
    pub host: String,
    pub port: u16,
    /// 路由感知 meta 目录（v0.1.20）：相对各 web 挂载根的子目录名（如 `"__meta"`）。
    /// 送 HTML 前按请求路径查 `<挂载root>/<html_meta>/<path>.json`，把 `title`/
    /// `description`/`og:*`/`twitter:*`/`canonical` 注入 `<head>`（值 HTML 转义，
    /// **不注入脚本**）。None = 不注入。该目录对静态服务不可见（命中即 404）。
    #[serde(default)]
    pub html_meta: Option<String>,
    /// 动态 meta 源（v0.1.25）：业务 handler 的**路由路径**（如 `"/v1/api/html-meta"`）。
    /// 送静态 HTML 前内部派发该 GET handler（原请求路径进 `?path=`，见 `server` 手册），
    /// 用其返回的 JSON 注入 `<head>`——与 `html_meta` **同一白名单键与转义**，另可带
    /// `cache_control` 覆盖本响应的缓存头。静态 JSON 打底、动态按 key 覆盖。
    ///
    /// 与 `html_meta` 的分工：静态 JSON 只能覆盖**构建期就知道**的路由（prerender 形态）；
    /// 需要按**数据**（issue 标题 / 分享页正文）注入时用本项。未配置 = 不派发。
    /// 装配期校验：必须在路由表里命中一个 GET 路由（拼错 fail-fast，不静默降级）。
    #[serde(default)]
    pub html_meta_handler: Option<String>,
    /// HTML 响应的 Cache-Control（v0.1.25）：**只管 HTML**（含 SPA 壳）——注入后同一份
    /// 壳可能因路由而异，不能再让中间层盲缓存。js/css/图片等资源不受影响（资源的长缓存
    /// 仍交前置反代，见已知限制）。None = 不加该头（与旧版逐字节一致）；
    /// 动态 handler 返回的 `cache_control` 优先于本项。
    #[serde(default)]
    pub html_cache_control: Option<String>,
    /// 站点级 CSP 调整（v0.1.148，REQ-G）：改写送出 HTML 里的
    /// `<meta http-equiv="Content-Security-Policy">`——`connect_src_append` 向
    /// connect-src 追加源（预签名直传的 S3 端点源），`upgrade_insecure_requests`
    /// 显式 false 时移除该指令（http-only 端点被强制升级 https 会握手失败）。
    /// 整段缺席 = 逐字节同旧行为。只改写/注入 CSP meta，不动其他 meta。
    #[serde(default)]
    pub content_security_policy: Option<CspCfg>,
    /// 静态层压缩与默认缓存策略（v0.1.116 OJ-9/10，`server.static:` 子段；`static`
    /// 是 Rust 关键字，serde rename 进出）。缺席 = 全默认（压缩与策略均开）。
    #[serde(default, rename = "static")]
    pub static_conf: StaticConf,
    /// 时长字符串（如 "30s"），parse_duration 解析。
    pub timeout: String,
    pub pool_size: u32,
    /// `bridge.call` 内部分发池尺寸（v0.1.131 上游 R7）：目标 endpoint 在隔离
    /// actor 池上执行，公共池不因 handler 自环代理耗尽。None = 与 pool_size 相同。
    #[serde(default)]
    pub dispatch_pool_size: Option<u32>,
    /// 上传体积上限（字节；超出 413）。axum 层再乘 2 做硬顶。
    pub max_upload_bytes: u64,
    /// blob 直传 PUT 路由（`PUT {base}/blob/{key}`，v0.1.30）的体积上限（字节，
    /// 默认 1 GiB）——与 handler 面的 `max_upload_bytes` 分开：直传不经 JsActor
    /// （无 30s timeout、不占 handler 内存上限）。
    #[serde(default = "default_blob_upload_max_bytes")]
    pub blob_upload_max_bytes: u64,
    /// 自定义响应头（v0.1.30）：全局默认（动态信封/静态站点/blob 响应都补）；
    /// 与框架自有头冲突时框架优先（只补缺，不覆盖）。默认空 = 行为不变。
    #[serde(default)]
    pub response_headers: std::collections::HashMap<String, String>,
    /// 路由级 timeout 覆盖（v0.1.30）：见 RouteTimeoutConf。默认空 = 全局 timeout 一统。
    #[serde(default)]
    pub route_timeouts: Vec<RouteTimeoutConf>,
    /// 日志目录：绝对路径原样；相对 → 相对 config 目录；未配置 → config 目录下的 ./logs。
    /// 不存在则自动创建。每次启动一个新文件 `server-<启动秒>_<pid>.log`，终端输出完整镜像落盘。
    #[serde(default)]
    pub logs_dir: Option<String>,
    /// 单个日志文件大小上限（单位 M；超过滚动为 `base.1.log` 依次后移）。
    /// 小于 100 时按 100 生效（下限钳制在应用侧 logging::init）。
    pub logs_max_m: u64,
    /// 日志文件保留个数（含活动文件，超出删除；最小生效值 2）。
    pub logs_keep_files: u32,
    /// 终端输出开关（**默认 false = 只落盘**，终端保持干净）。true → 额外回写终端
    /// （stdout 与 stderr 一起，因为 tracing 控制台层写的是 stderr）。
    /// CLI `--console-log` 可打开。非 unix 平台无落盘，此时强制保留终端输出。
    pub console_log: bool,
    /// 公钥路径（PEM 格式，用于验证证书签名）
    pub public_key_path: String,
    /// 证书路径（JWS 格式，包含荷载）
    pub certificate_path: String,
    /// 宽限期（天数），证书过期后仍可接受的额外时间
    pub grace_days: Option<u64>,
    /// 启动迁移门禁（§4.6）：auto=启动即 apply 待应用迁移；verify=只校验
    /// （账本落后/存在待应用 → fail-fast）；off=不做迁移。缺省按模式取值：
    /// dev=auto、release=verify（部署 = `oj build && oj migrate && oj server`）。
    #[serde(default)]
    pub migrate_on_start: Option<String>,
    /// 表归属守卫模式（§5.3）：warn（默认，违规仅告警）| deny（违规拒绝执行）。
    /// 非法值装配期 fail-fast。
    #[serde(default)]
    pub ownership_guard: Option<String>,
    /// CORS（v0.1.35）：段存在即启用；缺段 = 不挂 CORS 层（安全默认，与 auth/oidc 一致）。
    /// 具体头在 CorsCfg 内声明；装配期校验 credentials 需显式 origins（见 oj/src/app.rs）。
    #[serde(default)]
    pub cors: Option<CorsCfg>,
    /// 单 isolate 堆限额（字节，v0.1.40）：V8 near-heap-limit 触发即终止执行并丢弃
    /// 该 isolate（不回池），超限请求以 5xx 信封返回。默认 256 MiB；< 32 MiB 装配期
    /// fail-fast（低于 V8 正常启动余量，必是配置错误）。
    #[serde(default = "default_js_heap_limit_bytes")]
    pub js_heap_limit_bytes: u64,
    /// 入参契约校验开关（v0.1.44，PR-6 4b）：true = 按 handler 声明的 `.schema`
    /// 校验 params / query / body，违反 → **400**（详见 `contract::InputContract`）。
    ///
    /// **默认 true（fail-closed）**：声明了契约却不执行 = 假契约，与本项目对
    /// 「静默降级」的处理一致。`.schema` 是全新声明面，当前无人声明，
    /// 故升级不产生任何行为变化。
    #[serde(default = "default_true")]
    pub schema_validation: bool,
    /// 配置热更新 API 开关（v1，spec 2026-10-12）：true → 注册 `{base}/_system/config`
    /// GET/POST 触发热更；false（缺省）→ 该端点 404。热更是基础设施级触发器（可引发
    /// 后端重装配），与业务路由裸奔不等价，必须显式开启。
    #[serde(default)]
    pub reload_api: bool,
    /// MCP 端点（R7/R8/R9，spec 2026-10-30）：缺省 None = 不挂 `{base}/mcp`。
    #[serde(default)]
    pub mcp: Option<McpCfg>,
    /// 裸 JSON-RPC 2.0 端点：缺省 disabled。与 mcp 解耦的独立门。
    #[serde(default)]
    pub rpc: RpcCfg,
}

/// 站点级 CSP 调整（v0.1.148，REQ-G，见 ServerCfg.content_security_policy）。
#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct CspCfg {
    /// 追加到 CSP `connect-src` 的源（如 `http://192.168.65.2:9000`——预签名直传
    /// 的 S3 端点）。空 = 不动 connect-src。
    pub connect_src_append: Vec<String>,
    /// None = 不动该指令；Some(false) = 从 CSP 移除 `upgrade-insecure-requests`
    /// （http-only 端点被升级 https 必握手失败）；Some(true) = 确保存在。
    pub upgrade_insecure_requests: Option<bool>,
}

impl Default for ServerCfg {
    fn default() -> Self {
        Self {
            host: "localhost".into(),
            // 9778：与 README / sample/config.yaml / devkit 手册一致（此前为 778，
            // 省缺 port 的用户会静默落到与文档不同的端口）。
            port: 9778,
            html_meta: None,
            html_meta_handler: None,
            html_cache_control: None,
            content_security_policy: None,
            static_conf: StaticConf::default(),
            timeout: "30s".into(),
            pool_size: 4,
            dispatch_pool_size: None,
            max_upload_bytes: 10 * 1024 * 1024,
            blob_upload_max_bytes: default_blob_upload_max_bytes(),
            js_heap_limit_bytes: default_js_heap_limit_bytes(),
            schema_validation: default_true(),
            response_headers: Default::default(),
            route_timeouts: Vec::new(),
            logs_dir: None,
            logs_max_m: 100,
            logs_keep_files: 10,
            console_log: false,
            public_key_path: "".into(),
            certificate_path: "".into(),
            grace_days: Some(30),
            migrate_on_start: None,
            ownership_guard: None,
            cors: None,
            reload_api: false,
            mcp: None,
            rpc: RpcCfg::default(),
        }
    }
}

/// CORS 配置（v0.1.35，挂 `server.cors`）。段存在即启用，缺段 = 不挂 CORS 层。
/// 各字段存原始字符串，装配期在 `server/src/lib.rs` 解析为 tower-http 类型；
/// `credentials: true` 要求 `origins` 非空（否则装配期 fail-fast，避免 tower-http pan]。
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct CorsCfg {
    /// 允许源列表；空 = 允许任意源（AllowOrigin::any）。
    pub origins: Vec<String>,
    /// 允许方法（GET/POST/...）；空 = tower-http 默认（GET,HEAD,POST 等）。
    pub methods: Vec<String>,
    /// 允许请求头；空 = 反射请求里的 Access-Control-Request-Headers。
    pub headers: Vec<String>,
    /// 是否允许凭据（cookie/Authorization）；true 时 origins 必须非空。
    pub credentials: bool,
    /// 预检缓存秒数（max-age）；None = 不设。
    pub max_age: Option<u64>,
    /// 暴露给浏览器的响应头（Access-Control-Expose-Headers）；空 = 不额外暴露。
    pub expose: Vec<String>,
}

impl ServerCfg {
    /// 证书必配门禁判据：两个路径都配齐才算就绪（缺任一 → 装配拒绝启动）。
    /// 证书校验无任何开关——config 或 CLI 都无法绕过。
    pub fn cert_paths_configured(&self) -> bool {
        !self.public_key_path.trim().is_empty() && !self.certificate_path.trim().is_empty()
    }
}

/// 对象存储（OJ-5）：driver local|s3；local root 相对 config 目录。
// Serialize：装配层经 cfg JSON 透传给 oj-blob-s3 插件（Task 4.2，spec §3 按值传入）。
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct BlobCfg {
    pub driver: String,
    pub root: String,
    pub endpoint: Option<String>,
    pub bucket: Option<String>,
    pub region: Option<String>,
    pub access_key: Option<String>,
    pub secret_key: Option<String>,
    /// MinIO 等路径风格访问。
    pub path_style: bool,
}

/// fs 段（v0.1.53）：本地文件系统 jail。段存在即启用；root 相对路径按 config_dir
/// 解析（见 app.rs static_dir 同形）；`readonly: true` 时写类 API 全部拒绝。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct FsSection {
    pub root: String,
    pub readonly: bool,
}

impl Default for FsSection {
    fn default() -> Self {
        Self {
            root: "data".into(),
            readonly: false,
        }
    }
}

/// platform 段（ojm 地基，设计稿 §1.1）：平台特权统管——`modules` 管平台 API
/// 特权（reloadConfig 等）；`trusted_paths` 管路径授权根（fs 轴与 exec 路径占位符
/// 共用，缺省 = [fs.root]）；`exec` = 模块 × 命令授权矩阵（argv 模板，阶段 3 消费）。
/// 两名单独立；缺省省略 = 全 deny（fail-closed，对齐 `fs:` 未配置即 deny 的惯例）。
/// 本段只做形状解析：模板语法 / 路径存在性在装配期校验（见 bridge::platform 与 app.rs）。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlatformCfg {
    /// 平台特权模块名（config 白名单认定特权，设计稿关键决策 3）。
    #[serde(default)]
    pub modules: Vec<String>,
    /// 受控挂载根（设计稿 §1.2「抢注防护与受控挂载」）：特权模块的正经部署目录，
    /// 相对 config_dir 解析。名单非空时必配，且须作为 api mount 接入装配——
    /// 该根下的模块经 discover 获得归属与路由；其产物名豁免抢注检查，且
    /// `modules` 名单必须是它的子集（防「有特权无实现」的悬空配置）。
    #[serde(default)]
    pub root: Option<String>,
    /// 额外授权路径根（相对 config_dir 解析；不存在装配期 fail-fast）。
    #[serde(default)]
    pub trusted_paths: Vec<String>,
    /// 模块名 → exec 授权；列出该模块 = 授权其 exec。
    #[serde(default)]
    pub exec: BTreeMap<String, ExecAllowCfg>,
}

/// 单模块 exec 授权（`platform.exec.<module>`）：argv 模板 + 环境变量白名单。
/// `allow` 条目 = argv 模板（literal token 逐字相等、占位符吸收一个 token——
/// 形态详见设计稿 §1.1；本阶段原样保存，阶段 3 解析匹配）。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecAllowCfg {
    pub allow: Vec<String>,
    /// 透传环境变量白名单（值不进 JS 面，设计稿 §1.1；缺省空表 = 全 deny）。
    #[serde(default)]
    pub env: Vec<String>,
}

/// blob 段（spec §2 命名多后端）：平铺字段 = 旧单后端语法糖（等价 backends.default）；
/// `backends` 命名多后端。两者并存且平铺非默认 → 歧义报错（fail fast）。
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct BlobSection {
    pub driver: String,
    pub root: String,
    pub endpoint: Option<String>,
    pub bucket: Option<String>,
    pub region: Option<String>,
    pub access_key: Option<String>,
    pub secret_key: Option<String>,
    pub path_style: bool,
    /// 命名多后端：`blob.backends.<name>`。
    pub backends: HashMap<String, BlobCfg>,
    // ---- REQ-A 动态后端旋钮（v0.1.147；段级，不参与 entries 平铺歧义判定；
    // blob 段整段 restart_pending——改动重启生效）----
    /// 运行期动态注册开关（默认 false；关闭时 blob.register 族结构化 not_supported）。
    /// 装配期门禁：开启且租户启用 ⇒ 强制 tenant.require_signed_claim=true（fail-fast，
    /// 见 validate_dynamic_blob——租户 id 可伪造时注册权等于匿名开放面）。
    pub allow_dynamic_backends: bool,
    /// 单租户动态后端配额（默认 20；per-tenant 计数，跨租户互不挤占）。
    pub max_dynamic_backends: usize,
    /// 拒绝 RFC1918 私网 endpoint（默认 false = 允许自建 MinIO；
    /// loopback/链路本地/云 metadata 恒拒，无开关）。
    pub dynamic_deny_private_endpoints: bool,
    /// 单 part 上限（REQ-F v0.1.147；默认 5 GiB = S3 协议硬顶。**咨询值**——
    /// multipart 走预签名 URL 不经宿主，实际执行面在对象存储侧）。
    pub upload_part_max_bytes: u64,
}

impl Default for BlobSection {
    /// 平铺默认值与 BlobCfg 对齐（driver "local"/root "uploads"），
    /// 否则无法区分「未写平铺」与「写了默认平铺」（entries 歧义判定依赖）。
    fn default() -> Self {
        let d = BlobCfg::default();
        Self {
            driver: d.driver,
            root: d.root,
            endpoint: None,
            bucket: None,
            region: None,
            access_key: None,
            secret_key: None,
            path_style: false,
            backends: HashMap::new(),
            allow_dynamic_backends: false,
            max_dynamic_backends: 20,
            dynamic_deny_private_endpoints: false,
            upload_part_max_bytes: 5 * 1024 * 1024 * 1024,
        }
    }
}

impl BlobSection {
    /// 归一为命名后端表：backends 非空优先（平铺非默认并存 → Err 歧义）；
    /// 否则平铺字段 = default 单后端（旧格式兼容）。
    pub fn entries(&self) -> Result<HashMap<String, BlobCfg>, String> {
        let d = BlobCfg::default();
        let flat_used = self.driver != d.driver
            || self.root != d.root
            || self.endpoint.is_some()
            || self.bucket.is_some()
            || self.region.is_some()
            || self.access_key.is_some()
            || self.secret_key.is_some()
            || self.path_style;
        if !self.backends.is_empty() {
            if flat_used {
                return Err(
                    "blob: flat fields and backends: are mutually exclusive (use backends.default for the default backend)"
                        .into(),
                );
            }
            return Ok(self.backends.clone());
        }
        Ok(HashMap::from([(
            "default".to_string(),
            BlobCfg {
                driver: self.driver.clone(),
                root: self.root.clone(),
                endpoint: self.endpoint.clone(),
                bucket: self.bucket.clone(),
                region: self.region.clone(),
                access_key: self.access_key.clone(),
                secret_key: self.secret_key.clone(),
                path_style: self.path_style,
            },
        )]))
    }
}

impl Default for BlobCfg {
    fn default() -> Self {
        Self {
            driver: "local".into(),
            root: "uploads".into(),
            endpoint: None,
            bucket: None,
            region: None,
            access_key: None,
            secret_key: None,
            path_style: false,
        }
    }
}

/// ES 客户端（OJ-6）：`es:` 块存在即启用 es.* op；endpoint 尾斜杠由 EsClient.url_for 幂等剪除。
#[derive(Debug, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct EsCfg {
    pub endpoint: String,
}

/// 事件 broker（分布式事件总线）：`broker:` 块存在即按 `kind` 启用对应实现。
/// 缺省（无 `broker:` 段）= 进程内 `Bus`（零配置、保持现状）。
///
/// - `kind`：`"local"`（默认）/ `"kafka"` / `"rabbitmq"`。
/// - kafka：`brokers`（逗号分隔 bootstrap servers，必需）、`group`（消费组，默认 "oj-bus"）、
///   `topic_prefix`（物理 topic 前缀，可选）。
/// - rabbitmq：`url`（amqp URL，或取 `brokers[0]`）、`topic_prefix`（交换名，默认 "oj-bus"）。
// Serialize：装配层经 cfg JSON 透传给 bus 插件（Task 4.3，spec §3 按值传入）。
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct BrokerCfg {
    pub kind: String,
    #[serde(default)]
    pub brokers: Vec<String>,
    pub url: Option<String>,
    pub group: Option<String>,
    pub topic_prefix: Option<String>,
}

/// 匿名路径条目（v0.1.23）：字符串简写，或对象形态（带「有意一层」确认）。
///
/// 背景：v0.1.20 起尾 `/*` 收紧为**严格一层**，启动期对含尾 `/*` 的列表打聚合 WARN 提示改
/// `**`。但「尾段恰好一层」本身是四形态中的合法形态——尾段是动态段时只能用 `/*` 表达
/// （改 `**` 反而扩面：`**` 含零层与任意深），这类条目永远无法让 WARN 消音。
///
/// `one_layer: true` 即对该条目的显式确认：声明「这一层是有意的」，退出迁移 WARN。
/// v0.1.23 起 WARN 默认已改为**按影响面**判定（只在改 `**` 会真多命中已注册路由时才告警，
/// 见 `oj::app::warn_legacy_tail_wildcards`），本标记用于「明知影响面仍要严格一层」的人工确认。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnonPath {
    /// 简写：`- /auth/oidc/*`
    Plain(String),
    /// 对象：`- { path: "/auth/oidc/*", one_layer: true }`
    Detailed {
        path: String,
        /// 显式确认尾 `/*` 是**有意的一层**（非待迁移的旧式宽匹配）。
        one_layer: bool,
    },
}

/// 手写 `Deserialize`（不用 `#[serde(untagged)]`），两个理由：
/// ① **未知键必须报错**——`#{serde(untagged)}` 无法 `deny_unknown_fields`，`one_layr: true`
///    这样的笔误会**静默**解析成 `one_layer=false`，用户以为已消音而实际没有，正好违背
///    `validate_anon_paths`「不让配置撒谎」的立论；
/// ② **报错要能定位**——untagged 的报错只给「did not match any variant」并把位置指到
///    序列首元素（下游列表动辄 10+ 条），这里给出「合法形态长什么样 + 哪个键不认识」。
impl<'de> Deserialize<'de> for AnonPath {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;

        impl<'de> serde::de::Visitor<'de> for V {
            type Value = AnonPath;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("字符串简写 \"/path/*\"，或对象 { path: \"/path/*\", one_layer: true }")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<AnonPath, E> {
                Ok(AnonPath::Plain(v.to_string()))
            }

            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<AnonPath, E> {
                Ok(AnonPath::Plain(v))
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut m: A,
            ) -> Result<AnonPath, A::Error> {
                let mut path: Option<String> = None;
                let mut one_layer = false;
                while let Some(key) = m.next_key::<String>()? {
                    match key.as_str() {
                        "path" => path = Some(m.next_value()?),
                        "one_layer" => one_layer = m.next_value()?,
                        other => {
                            return Err(serde::de::Error::custom(format!(
                                "anonymous_paths 条目只认 `path` 与 `one_layer` 两个键，\
                                 收到未知键 `{other}`（拼写错误？）——合法形态：字符串 \
                                 \"/path/*\" 或对象 {{ path: \"/path/*\", one_layer: true }}"
                            )));
                        }
                    }
                }
                let path = path.ok_or_else(|| {
                    serde::de::Error::custom(
                        "anonymous_paths 对象形态缺 `path`（合法形态：{ path: \"/path/*\", \
                         one_layer: true }；只要确认一层时可省 one_layer）",
                    )
                })?;
                Ok(AnonPath::Detailed { path, one_layer })
            }
        }

        d.deserialize_any(V)
    }
}

impl AnonPath {
    /// 条目路径（两种形态同口径）。
    pub fn path(&self) -> &str {
        match self {
            AnonPath::Plain(p) => p,
            AnonPath::Detailed { path, .. } => path,
        }
    }

    /// 是否显式确认为「有意的严格一层」（退出迁移 WARN）。
    pub fn one_layer(&self) -> bool {
        matches!(
            self,
            AnonPath::Detailed {
                one_layer: true,
                ..
            }
        )
    }
}

/// 匿名路径列表 → 路径字符串列表（server `Pipeline` 与 oj-auth 插件 cfg 都只要字符串；
/// 插件侧因此零改动，ABI 不变）。
pub fn anon_paths(list: &[AnonPath]) -> Vec<String> {
    list.iter().map(|p| p.path().to_string()).collect()
}

/// 装配期校验（fail-fast）：`one_layer` 只对尾 `/*` 条目有意义——挂在别的条目上是无效
/// 标记（WARN 本就不会点名它），静默接受等于让配置撒谎。
///
/// 判据用**段级**口径（末段 == `"*"`）而非裸后缀，与匹配层 `serve::path_matches` 的
/// 「忽略空段」保持一致：`/idp/*/` 在运行期就是严格一层，标 `one_layer` 合法。
/// （迁移 WARN 的 `is_legacy_prefix_shape` 有意仍用裸后缀——它对齐的是 v0.1.19
/// `strip_suffix("/*")` 的历史口径，两处差异是刻意的。）
/// PR-4 装配校验：堆限额 < 32 MiB fail-fast（低于 V8 正常启动余量，必是配置错误）；
/// 0 同样拒绝（「不限额」应删掉该键走 None 路径，而非写 0 造成歧义）。
pub fn validate_server_limits(cfg: &Config) -> Result<(), String> {
    const MIN: u64 = 32 * 1024 * 1024;
    if cfg.server.js_heap_limit_bytes < MIN {
        return Err(format!(
            "server.js_heap_limit_bytes: {} is below the minimum {} (bytes) — configure a sane per-isolate heap limit or remove the key for the default",
            cfg.server.js_heap_limit_bytes, MIN
        ));
    }
    Ok(())
}

/// PR-9 装配校验：require_signed_claim 需要 tenant.enable 与 auth 守卫同时存在
/// （没有验签方就没有「声明」；关着租户却要求声明绑定是配置矛盾）。
pub fn validate_tenant_binding(cfg: &Config, has_auth: bool) -> Result<(), String> {
    if !cfg.tenant.require_signed_claim {
        return Ok(());
    }
    if !cfg.tenant.enable {
        return Err(
            "tenant.require_signed_claim: needs tenant.enable=true (signed claim binding only applies to tenant injection)".into(),
        );
    }
    if !has_auth {
        return Err(
            "tenant.require_signed_claim: needs an auth guard (auth: section) — the tenant id must come from a verified token claim, not the raw header".into(),
        );
    }
    Ok(())
}

/// REQ-A（v0.1.147）：动态 blob 后端注册的租户信任前置——默认部署 tenant_id 是裸 header
/// （可伪造），动态后端持有 AK/SK 且注册权绑在租户名空间上；开着开关而不验签 = 给匿名
/// 开注册面。装配期 fail-fast（本仓库门禁惯例），多租户部署必须 `require_signed_claim=true`。
pub fn validate_dynamic_blob(cfg: &Config) -> Result<(), String> {
    if cfg.blob.as_ref().map(|b| b.allow_dynamic_backends) != Some(true) {
        return Ok(());
    }
    if !cfg.tenant.enable {
        return Ok(()); // 无租户部署：匿名请求在 op 层恒拒 register，无伪造面
    }
    if !cfg.tenant.require_signed_claim {
        return Err(
            "blob.allow_dynamic_backends: needs tenant.require_signed_claim=true when tenants are enabled (tenant id must come from a verified claim, not the raw header)".into(),
        );
    }
    Ok(())
}

pub fn validate_anon_paths(cfg: &Config) -> Result<(), String> {
    let check = |what: &str, list: &[AnonPath]| -> Result<(), String> {
        for p in list {
            let tail_is_star = p
                .path()
                .split('/')
                .rfind(|s| !s.is_empty())
                .is_some_and(|s| s == "*");
            if p.one_layer() && !tail_is_star {
                return Err(format!(
                    "{what}: {:?} 标了 one_layer，但末段不是 \"*\" —— 该标记只用于确认「有意的严格一层」",
                    p.path()
                ));
            }
        }
        Ok(())
    };
    // 保留段黑名单（v0.1.122 B10）：这些面各有独立验签通道（reload / tasks API /
    // WS / 平台特权面），admit 的 anon 短路对它们不生效——声明即「让配置撒谎」，
    // 装配期拒装。`auth` 段不在列：业务登录端点走 admit，匿名声明是既有合法用法。
    const RESERVED_ANON_PREFIXES: &[&str] = &["_platform", "_system", "_lifecycle", "tasks"];
    let check_reserved = |list: &[AnonPath]| -> Result<(), String> {
        for p in list {
            let first = p
                .path()
                .split('/')
                .find(|s| !s.is_empty())
                .unwrap_or_default();
            if let Some(seg) = RESERVED_ANON_PREFIXES.iter().find(|s| **s == first) {
                return Err(format!(
                    "auth.anonymous_paths: anonymous path {:?} under reserved prefix /{seg} — denied",
                    p.path()
                ));
            }
        }
        Ok(())
    };
    check("tenant.anonymous_paths", &cfg.tenant.anonymous_paths)?;
    if let Some(a) = &cfg.auth {
        check("auth.anonymous_paths", &a.anonymous_paths)?;
        check_reserved(&a.anonymous_paths)?;
    }
    Ok(())
}

/// http_sso 段装配期校验（v0.1.61）：kind 白名单 / form 必 success_when / cas2 必两 URL /
/// name 禁 `:` / HTTPS 门禁（allow_http 显式放行）。load 期统一执行。
pub fn validate_http_sso(cfg: &Config) -> Result<(), String> {
    let Some(provs) = &cfg.http_sso else {
        return Ok(());
    };
    for (name, p) in provs {
        if name.contains(':') {
            return Err(format!("http_sso.{name}: name must not contain ':'"));
        }
        match p.kind.as_str() {
            "form" => {
                if p.success_when.is_empty() {
                    return Err(format!("http_sso.{name}: form requires success_when"));
                }
            }
            "cas2" => {
                if p.cas_validate_url.is_empty() || p.callback_url.is_empty() {
                    return Err(format!(
                        "http_sso.{name}: cas2 requires cas_validate_url and callback_url"
                    ));
                }
            }
            other => {
                return Err(format!(
                    "http_sso.{name}: unknown kind {other:?} (form | cas2)"
                ));
            }
        }
        for (what, url) in [
            ("login_url", &p.login_url),
            ("cas_validate_url", &p.cas_validate_url),
            ("callback_url", &p.callback_url),
        ] {
            if !url.is_empty() && !url.starts_with("https://") && !p.allow_http {
                return Err(format!(
                    "http_sso.{name}: {what} must be https (set allow_http: true to override)"
                ));
            }
        }
    }
    Ok(())
}

/// mounts 结构校验（v0.1.58 规则 1/2 + 「api/web 恰好其一」）。load 期统一执行；
/// 跨条目前缀判定用轻量归一（去尾斜杠，`/docs` 与 `/docs/` 同 prefix）——
/// 「必须以 `/` 开头 / 目录 canonicalize / 逐条目 dev-release 判定」归装配期
/// `resolve_mounts`（规则 4，oj/src/app.rs）。
pub fn validate_mounts(mounts: &[MountConf]) -> Result<(), String> {
    let norm = |p: &str| {
        let t = p.trim_end_matches('/');
        if t.is_empty() {
            "/".to_string()
        } else {
            t.to_string()
        }
    };
    for (i, m) in mounts.iter().enumerate() {
        let at = |what: String| format!("mounts[{i}] (prefix {:?}): {what}", m.prefix);
        if m.prefix.trim().is_empty() {
            return Err(at("prefix must not be empty (omit the key instead)".into()));
        }
        match (&m.api, &m.web) {
            (Some(_), Some(_)) => {
                return Err(at(
                    "`api` and `web` are mutually exclusive — one mount = one directory".into(),
                ));
            }
            (None, None) => {
                return Err(at("exactly one of `api` or `web` is required".into()));
            }
            (Some(a), None) => {
                if a.trim().is_empty() {
                    return Err(at("api must not be empty (omit the key instead)".into()));
                }
                if a.contains("://") {
                    if !is_http_url(a) {
                        return Err(at("unsupported URL scheme in api (only http/https)".into()));
                    }
                    match &m.sha256 {
                        None => {
                            return Err(at("URL api mount requires sha256 integrity anchor (compute: shasum -a 256 file)".into()));
                        }
                        Some(h) if !is_sha256_hex(h) => {
                            return Err(at("sha256 must be 64 hex chars".into()));
                        }
                        _ => {}
                    }
                } else {
                    if m.sha256.is_some() {
                        return Err(at("sha256 only applies to URL api mounts".into()));
                    }
                    if m.cache.is_some() {
                        return Err(at("cache only applies to URL api mounts".into()));
                    }
                }
            }
            (None, Some(w)) => {
                if w.trim().is_empty() {
                    return Err(at("web must not be empty (omit the key instead)".into()));
                }
                if w.contains("://") {
                    return Err(at(
                        "web mounts are local directories only (URL not allowed)".into(),
                    ));
                }
            }
        }
        if m.spa == Some(true) && m.web.is_none() {
            return Err(at("`spa: true` only applies to a web mount".into()));
        }
    }
    // 同类重复拒绝（api×api / web×web）；同 prefix 一条 api + 一条 web 合法（api 优先）。
    let mut seen: Vec<(String, bool)> = Vec::new(); // (归一 prefix, is_api)
    for (i, m) in mounts.iter().enumerate() {
        let p = norm(&m.prefix);
        let is_api = m.api.is_some();
        if seen.iter().any(|(q, a)| *q == p && *a == is_api) {
            let kind = if is_api { "api" } else { "web" };
            return Err(format!(
                "mounts[{i}]: duplicate {kind} mount prefix {p:?} (same-kind duplicates are rejected; one api + one web on the same prefix is allowed)"
            ));
        }
        seen.push((p, is_api));
    }
    // spa 约束：`spa: true` 要求同 prefix 无 api 挂载（配对 web 不回落；嵌套 api
    // 经最长前缀命中吞不掉，也轮不到该 web 的回落）。
    for (i, m) in mounts.iter().enumerate() {
        if m.spa != Some(true) {
            continue;
        }
        let p = norm(&m.prefix);
        if mounts
            .iter()
            .any(|o| o.api.is_some() && norm(&o.prefix) == p)
        {
            return Err(format!(
                "mounts[{i}]: `spa: true` requires no api mount on the same prefix {p:?}"
            ));
        }
    }
    Ok(())
}

/// 旧站点键检测（v0.1.58 规则 3）：`server.*` 五旧键（含 `api_prefix` 的 serde alias
/// `base`）任一出现 → 报错并输出迁移后的 `mounts:` YAML。在 `load_with_extra` 的
/// **解密后 Value 树上、typed 反序列化之前**检测——`ServerCfg` 无 `deny_unknown_fields`，
/// 删字段后旧键会被静默忽略，此处是唯一防线；加密/明文两路径统一走这棵树。
pub fn detect_legacy_server_keys(value: &serde_yaml::Value) -> Result<(), String> {
    let Some(server) = value.get("server").and_then(|s| s.as_mapping()) else {
        return Ok(());
    };
    let has = |k: &str| server.get(k).is_some_and(|v| !v.is_null());
    // `base` 与 `api_prefix` 同物（alias）：并存时 serde 报 duplicate field，
    // 单独出现时按同一概念报告，不重复列两行。
    let mut hit: Vec<String> = Vec::new();
    if has("api_prefix") || has("base") {
        hit.push("api_prefix".into());
    }
    for k in ["app_path", "app_prefix", "static_sites", "app_spa_fallback"] {
        if has(k) {
            hit.push(k.into());
        }
    }
    if hit.is_empty() {
        return Ok(());
    }
    Err(legacy_migration_message(server, &hit))
}

/// 旧写法 → 新写法逐键两列 + 等价 `mounts:` 块（规则 3）。`app_spa_fallback: true`
/// 作用于**每一个** web 条目——旧版它是全局开关（StaticOpts.spa_fallback），
/// 只映射主站点会静默丢掉 static_sites 的 SPA 行为（评审 F1）。
fn legacy_migration_message(server: &serde_yaml::Mapping, hit: &[String]) -> String {
    let s = |k: &str| server.get(k).and_then(|v| v.as_str()).map(str::to_string);
    let app_path = s("app_path");
    let app_prefix = s("app_prefix").unwrap_or_else(|| "/".into());
    let spa = server
        .get("app_spa_fallback")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let mut per_key: Vec<String> = Vec::new();
    let mut entries: Vec<String> = Vec::new();
    let entry = |prefix: &str, web: &str| {
        let mut e = format!("  - prefix: {prefix:?}\n    web: {web:?}");
        if spa {
            e.push_str("\n    spa: true");
        }
        e
    };
    if let Some(p) = &app_path {
        per_key.push(format!(
            "  server.app_path + server.app_prefix {app_prefix:?}  →  {{ prefix: {app_prefix:?}, web: {p:?} }}"
        ));
        entries.push(entry(&app_prefix, p));
    } else if hit.iter().any(|k| k == "app_path" || k == "app_prefix") {
        per_key.push("  server.app_prefix（无 app_path）  →  跳过：无主站点可迁移".into());
    }
    // static_sites 逐条（含 headers）。
    if let Some(list) = server.get("static_sites").and_then(|v| v.as_sequence()) {
        for (i, site) in list.iter().enumerate() {
            let (prefix, path) = (
                site.get("prefix").and_then(|v| v.as_str()).unwrap_or("?"),
                site.get("path").and_then(|v| v.as_str()).unwrap_or("?"),
            );
            per_key.push(format!(
                "  server.static_sites[{i}] (prefix {prefix:?})  →  {{ prefix: {prefix:?}, web: {path:?} }}"
            ));
            let mut e = entry(prefix, path);
            if let Some(headers) = site.get("headers").and_then(|v| v.as_mapping()) {
                let pairs: Vec<String> = headers
                    .iter()
                    .filter_map(|(k, v)| {
                        Some(format!(
                            "{}: {}",
                            k.as_str()?,
                            serde_yaml::to_string(v).ok()?.trim()
                        ))
                    })
                    .collect();
                if !pairs.is_empty() {
                    e.push_str(&format!("\n    headers: {{ {} }}", pairs.join(", ")));
                }
            }
            entries.push(e);
        }
    }
    if server.get("app_spa_fallback").is_some() {
        per_key.push(format!(
            "  server.app_spa_fallback: {spa}  →  每个 web 条目的 `spa: {spa}`（旧版为全局开关）"
        ));
    }
    // api_prefix / base：无从机械映射（目录只有用户知道）。
    if let Some(p) = s("api_prefix").or_else(|| s("base")) {
        per_key.push(format!(
            "  server.api_prefix {p:?}  →  api 挂载自带完整 prefix（CLI -b 不再需要）：\n     - prefix: {p:?}\n       api: <api 目录>"
        ));
        entries.push(format!("  # - prefix: {p:?}\n  #   api: \"<api 目录>\""));
    }
    let mounts_block = if entries.is_empty() {
        "  (no web/static entries to migrate — api mounts are hand-written)".to_string()
    } else {
        entries.join("\n")
    };
    format!(
        "config uses removed `server.*` site keys (v0.1.58): {} — migrate to top-level `mounts:`\n\
         (one line = one URL prefix + one directory; api and web are separate entries)\n\n\
         old → new:\n{}\n\n\
         equivalent `mounts:` block:\nmounts:\n{}\n\n\
         see docs/user-manual.md §3 (mounts)",
        hit.join(", "),
        per_key.join("\n"),
        mounts_block
    )
}

/// 多租户注入（OJ-3）：enable 后 handle() 从 header 提取租户 id 注入 http.tenantId。
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct TenantCfg {
    pub enable: bool,
    pub header_key: String,
    /// 浏览器跳转腿豁免（去 base 后路径；尾 "/*" 一层通配）——OIDC 回跳带不了自定义头。
    pub anonymous_paths: Vec<AnonPath>,
    /// 多租户 SQL 防护（默认 off=false；true=deny 缺租户条件即拒；"warn"=仅告警软过渡）。
    /// 反序列化在 config.rs（三态共用 bridge::SqlGuard 一个类型）。
    #[serde(default)]
    pub sql_guard: crate::bridge::SqlGuard,
    /// PR-9（v0.1.41）：租户只认**验签后的 claim**（JWT `claims.tenant`）——裸租户头
    /// 不再自证（带头仅作与 claim 的一致性复核，缺失/不符 403）。需要 auth 守卫与
    /// tenant.enable 同时开启（装配期 fail-fast，见 validate_tenant_binding）。
    #[serde(default)]
    pub require_signed_claim: bool,
    /// 共享表白名单：schema.yaml 标 `tenant: false` 的表须在此列出才生效（fail-closed；
    /// 空 = 共享表声明被忽略，仍按受租户约束校验 tenant_id 列）。
    #[serde(default)]
    pub shared_allow: Vec<String>,
    /// `db.asTenant` 开关（v0.1.20）：匿名请求（anonymous_paths 命中且无租户头）允许
    /// handler 显式声明本次查询的租户身份。**默认 false** —— id 由 handler 自选、平台
    /// 无从校验，是「授信 handler」而非平台校验，故比 `db.asSystem` 多一道开关。
    #[serde(default)]
    pub allow_as_tenant: bool,
}

impl Default for TenantCfg {
    fn default() -> Self {
        Self {
            enable: false,
            require_signed_claim: false,
            header_key: "X-TENANT-ID".into(),
            anonymous_paths: Vec::new(),
            sql_guard: crate::bridge::SqlGuard::Off,
            shared_allow: Vec::new(),
            allow_as_tenant: false,
        }
    }
}

/// SqlGuard 三态反序列化：bool（true=Deny/false=Off）或字符串 off|warn|deny。
impl<'de> serde::Deserialize<'de> for crate::bridge::SqlGuard {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        match serde_yaml::Value::deserialize(d)? {
            serde_yaml::Value::Bool(false) => Ok(crate::bridge::SqlGuard::Off),
            serde_yaml::Value::Bool(true) => Ok(crate::bridge::SqlGuard::Deny),
            serde_yaml::Value::String(s) => match s.as_str() {
                "off" | "false" => Ok(crate::bridge::SqlGuard::Off),
                "warn" => Ok(crate::bridge::SqlGuard::Warn),
                "deny" => Ok(crate::bridge::SqlGuard::Deny),
                other => Err(Error::custom(format!(
                    "tenant.sql_guard: illegal value {other:?} (true|false|warn|deny)"
                ))),
            },
            _ => Err(Error::custom("tenant.sql_guard: expected bool or string")),
        }
    }
}

/// JWT 鉴权（OJ-4）：`auth:` 块存在即启用；jwt_secret 空 = 装配 fail-fast。
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct AuthCfg {
    pub jwt_secret: String,
    /// HS256 | HS384 | HS512。
    pub signing_method: String,
    pub access_token_duration: String,
    pub refresh_token_duration: String,
    /// 免鉴权路径（去 base 后）；结尾 "/*" = 一层前缀通配。条目可为字符串简写或
    /// 对象形态（`{ path, one_layer }`，见 `AnonPath`）。
    pub anonymous_paths: Vec<AnonPath>,
    /// cookie 会话形态（oj-4）：原样透传 oj-auth 插件（`{"enabled":true,...}`，
    /// 键契约属插件 schema）；缺省 None = 纯 Bearer。
    #[serde(default)]
    pub cookie: Option<serde_json::Value>,
}

impl Default for AuthCfg {
    fn default() -> Self {
        Self {
            jwt_secret: String::new(),
            signing_method: "HS256".into(),
            access_token_duration: "60s".into(),
            refresh_token_duration: "720h".into(),
            anonymous_paths: Vec::new(),
            cookie: None,
        }
    }
}

/// SMTP 投递（mail 轴，spec 2026-09-15）：段存在即启用 `mail.*` 全局（须配 oj-mail 插件）。
///
/// **一段两用**：整段序列化为 JSON 交给 `oj-mail` 插件建 transport（凭据只走插件、
/// 不落宿主 JS 面）；宿主另经 `MailConfig::from_value` 只吸收每个 profile 的
/// `allowed_from`/`allowed_recipients` 做前置白名单校验。二者读同一段配置
/// （装配层把同一份 JSON 同时喂插件 cfg 与宿主校验面，避免两边分叉）。
///
/// 顶层除全局键（`workers`/`queue_capacity`/`max_attachment_bytes`/
/// `max_total_attachment_bytes`）外**每个键都是一个 profile**（键 = `Mail(key)` /
/// `mail.send` 的 profile 名）；未声明的键即未知 profile → 调用返回 `{code:5}`。
/// **新增全局键必须加进 `SmtpSection` 的显式字段**，否则会被 `flatten` 当 profile 解析。
// Serialize：装配层原样透传给 oj-mail 插件（spec §3 按值传入；空字段省略而非 null
// ——插件侧 `ProfileCfg` 是强类型 `Deserialize`，`null` 会直接报错）。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct SmtpSection {
    /// worker 线程数（省略 = 宿主默认）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workers: Option<usize>,
    /// 有界队列容量（省略 = 宿主默认；满即背压，不无界堆积）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_capacity: Option<usize>,
    /// 单附件字节上限（省略 = 宿主默认 `MAIL_MAX_ATTACHMENT_BYTES`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_attachment_bytes: Option<usize>,
    /// 单封全部附件合计字节上限（省略 = 宿主默认 `MAIL_MAX_TOTAL_ATTACHMENT_BYTES`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_total_attachment_bytes: Option<usize>,
    /// profile 名 → 配置（`flatten` 收拢其余顶层键；键序不影响语义）。
    /// **注意**：新增全局键必须在此显式声明 —— `flatten` 会把未知顶层键当 profile
    /// 结构体解析，数值键会直接报 `invalid type: integer, expected struct SmtpProfileCfg`。
    #[serde(flatten)]
    pub profiles: HashMap<String, SmtpProfileCfg>,
}

/// 单个 mail profile 的连接与投递配置（**镜像 `oj-mail` 插件 schema**：字段名/取值域一致，
/// 宿主不解释连接字段，只保证类型化解析与「空字段省略」的过线形态）。
/// 校验（`tls: none` 须显式 `allow_none_tls` 等）归插件 init：宿主不做第二套判断。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct SmtpProfileCfg {
    /// SMTP 服务器主机名（同时用作 TLS 证书校验域名）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// SMTP 端口。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// 加密模式：`tls`（隐式 TLS）| `starttls`（强制升级）| `none`（明文，须显式许可）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls: Option<String>,
    /// 显式允许 `tls: none`（明文）。缺省 = 拒绝（fail-closed）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_none_tls: Option<bool>,
    /// 认证机制：`login` | `xoauth2`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mechanism: Option<String>,
    /// 认证用户名（无认证中继可省略）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// 认证口令（`mechanism: login` 用）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pass: Option<String>,
    /// XOAUTH2 凭据（`mechanism: xoauth2` 用；本版仅静态 `access_token`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub xoauth2: Option<SmtpXOAuth2Cfg>,
    /// 单次 SMTP 命令超时（秒；省略 = 插件默认 30）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
    /// 本地落盘目录：给定时**不发网络**，`.eml` 写进该目录（FileTransport：测试/归档通道）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_transport: Option<String>,
    /// 发件人白名单（后缀匹配、大小写不敏感）。**空表 = 拒绝**（fail-closed）。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allowed_from: Vec<String>,
    /// 收件人白名单（to/cc/bcc 后缀匹配）。**空表 = 拒绝**（fail-closed）。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allowed_recipients: Vec<String>,
}

/// XOAUTH2 凭据（`mechanism: xoauth2`）：本版只用静态 `access_token`；
/// 只给 `refresh_token` 由插件 fail-loud（刷新流程未支持）。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct SmtpXOAuth2Cfg {
    /// 静态访问令牌（submit 时作为 Bearer 使用）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    /// 刷新令牌（本版不消费，仅为给出明确报错而解析）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
}

/// RP 客户端注册：tenant → 外部 IdP（issuer + 凭证）。
#[derive(Debug, Deserialize, Clone)]
pub struct OidcRpCfg {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    #[serde(default = "default_oidc_scope")]
    pub scope: String,
}

fn default_oidc_scope() -> String {
    "openid".into()
}

/// OP 侧 client 白名单：redirect_uri 精确串 + 租户绑定。
#[derive(Debug, Deserialize, Clone)]
pub struct OidcClientCfg {
    pub secret: String,
    pub redirect_uris: Vec<String>,
    pub tenant: String,
}

/// OIDC（spec 2026-09-05 §3.1）：段存在即启用；private_key_path 相对 config 目录。
#[derive(Debug, Deserialize, Default, Clone)]
#[serde(default)]
pub struct OidcSection {
    pub issuer: String,
    pub private_key_path: String,
    pub rp: HashMap<String, OidcRpCfg>,
    pub clients: HashMap<String, OidcClientCfg>,
}

/// HTTP 表单 / CAS SSO 提供者（v0.1.61，spec 2026-10-11 §一）。`http_sso:` 段存在即启用；
/// map 键 = 提供者名（禁 `:`，JIT 键按 `:` 切分）。段内敏感值写 ENC[...]——装载期整树
/// 自动解封（secret.rs decrypt_tree），无私钥 fail-fast。
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct HttpSsoProvider {
    /// form | cas2
    pub kind: String,
    /// form: 凭据校验端点；cas2: CAS /login
    #[serde(default)]
    pub login_url: String,
    /// cas2 必填：ticket 校验端点（/serviceValidate）
    #[serde(default)]
    pub cas_validate_url: String,
    /// cas2 必填：本站回跳绝对 URL（装配期固定，禁从请求 Host 派生——防 ticket 校验被引偏）
    #[serde(default)]
    pub callback_url: String,
    /// 缺省 username
    #[serde(default = "default_sso_user_field")]
    pub user_field: String,
    /// 缺省 password
    #[serde(default = "default_sso_pass_field")]
    pub pass_field: String,
    /// form 出站编码：form（urlencoded，缺省）| json
    #[serde(default = "default_sso_body_encoding")]
    pub body_encoding: String,
    /// 附加固定字段（app_id 等；secret 类值写 ENC[...]）
    #[serde(default)]
    pub extra_fields: HashMap<String, serde_json::Value>,
    /// 成功判定：点路径 → 期望值，全部命中即成功；form 必填
    #[serde(default)]
    pub success_when: HashMap<String, serde_json::Value>,
    /// 用户信息映射：本地 users 列 → 上游响应点路径
    #[serde(default)]
    pub profile: HashMap<String, String>,
    /// 显式允许 http:// 上游（内网联调）。缺省拒绝（fail-closed，同 smtp allow_none_tls 口径）
    #[serde(default)]
    pub allow_http: bool,
}

fn default_sso_user_field() -> String {
    "username".into()
}
fn default_sso_pass_field() -> String {
    "password".into()
}
fn default_sso_body_encoding() -> String {
    "form".into()
}

// 手写 Default（不用 derive）：derive 会把 user_field/pass_field/body_encoding 置空串、
// 绕过 serde 缺省函数——Rust 侧直接构造（测试/编程装配）会得到「空字段名」的坏配置。
impl Default for HttpSsoProvider {
    fn default() -> Self {
        Self {
            kind: String::new(),
            login_url: String::new(),
            cas_validate_url: String::new(),
            callback_url: String::new(),
            user_field: default_sso_user_field(),
            pass_field: default_sso_pass_field(),
            body_encoding: default_sso_body_encoding(),
            extra_fields: HashMap::new(),
            success_when: HashMap::new(),
            profile: HashMap::new(),
            allow_http: false,
        }
    }
}

/// 长任务池配置（spec 2026-09-07 §6）。dir 相对 API 目录（dev=src/、release=dist/）。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct TasksCfg {
    /// 任务池目录（相对 API 目录）。
    pub dir: String,
    /// 任务数上限（超过 = fail-fast，防误配打满机器）。
    pub max: usize,
    /// 停机宽限秒数：flag 置位后任务有此窗口自然收场，到期看门狗强杀。
    pub stop_grace_secs: u64,
    /// 池化任务执行体池（v0.2 事件驱动 PRD v2 §6.8）。
    pub pool: TaskPoolCfg,
    /// crontab 配置（相对 API 目录；文件缺失 = 无定时任务）。
    pub crontab: String,
    /// 执行事件日志（JSONL；disabled = 不写盘）。
    pub event_log: TaskEventLogCfg,
}

/// 池化任务执行体配置。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct TaskPoolCfg {
    /// Worker 线程数（每 Worker 一个 Bridge，多任务交替执行 loop_body）。
    pub workers: usize,
    /// 单轮 loop_body 看门狗超时（毫秒；0 = 5s 默认在 default()）。
    pub loop_body_timeout_ms: u64,
    /// 轮间节奏（毫秒）：忙扫每轮后 sleep 这么久，防 trivial loop_body 空转独占 Worker。
    /// 0 = 不限制（忙扫结束立即轮转——压测语义，生产会被空转打满 CPU）。
    pub interval_ms: u64,
}

impl Default for TaskPoolCfg {
    fn default() -> Self {
        Self {
            workers: 4,
            loop_body_timeout_ms: 5000,
            interval_ms: 100,
        }
    }
}

/// Worker isolate 执行体配置（v0.1.149 P0，`work:` 段）：并发度与字节预算。
/// 与长任务 TaskPoolCfg 分立——worker 是按请求起的 isolate 执行体，不是常驻轮转池。
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default)]
pub struct WorkCfg {
    /// worker isolate 并发上限。
    pub max_workers: usize,
    /// 单笔工单看门狗（毫秒），到期强杀（信封 kind = terminated）。
    pub budget_ms: u64,
    /// 单条消息（载荷或回包）字节上限（信封 kind = overweight）。实际生效的
    /// 投递口闸 = min(本值, worker 生效堆限额/2)——heap 50% 前置闸（v0.1.150 P1a，
    /// spec §5.1）：worker 无生效限额时即本值；缺省 128MiB 恰为缺省堆 256MiB 之半，
    /// 行为不变。
    pub max_message_bytes: u64,
    /// 全部 in-flight 工单字节总上限（WorkSlab 记账口径，见 bridge::work_pool）。
    pub max_slab_bytes: u64,
    /// 空 worker 退役（秒）。
    pub idle_ttl_secs: u64,
}

impl Default for WorkCfg {
    fn default() -> Self {
        Self {
            max_workers: 2,
            budget_ms: 30_000,
            max_message_bytes: 128 * 1024 * 1024,
            max_slab_bytes: 256 * 1024 * 1024,
            idle_ttl_secs: 300,
        }
    }
}

/// 任务执行事件日志配置。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct TaskEventLogCfg {
    pub enabled: bool,
    /// 相对进程 CWD（对齐 logs/ 布局）。
    pub path: String,
    /// 单文件滚动上限 MB（0 = 不滚动，ponytail：先一刀切复制数）。
    pub max_mb: u64,
}

impl Default for TaskEventLogCfg {
    fn default() -> Self {
        Self {
            enabled: true,
            path: "logs/task-events.jsonl".into(),
            max_mb: 16,
        }
    }
}

impl Default for TasksCfg {
    fn default() -> Self {
        Self {
            dir: "tasks".into(),
            max: 64,
            stop_grace_secs: 30,
            pool: TaskPoolCfg::default(),
            crontab: "task/crontab.yaml".into(),
            event_log: TaskEventLogCfg::default(),
        }
    }
}

/// 凭据密封（v0.1.33）：config 里 `ENC[...]` 密文值的密钥位置。
///
/// **公钥可随仓库走**（`oj secret seal` 用它加密，见不解密权）；**私钥只在部署机**
/// ——本段只是私钥的**位置**（PEM 内容本身不该进 config，否则等于把钥匙贴在同一张纸上）。
/// 私钥三通道（优先级从高到低）：`OJ_SECRET_KEY`（内联 PEM）> `OJ_SECRET_KEY_FILE`
/// （文件路径）> 本段 `private_key_path`（相对 config 目录）。
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct SecretsCfg {
    /// 解密私钥 PEM 路径（相对 config 目录；绝对路径原样）。
    #[serde(default)]
    pub private_key_path: Option<String>,
    /// 加密公钥 PEM 路径（`oj secret seal` 未显式给 `-k` 时用；可选）。
    #[serde(default)]
    pub public_key_path: Option<String>,
}

/// WS 运行时配置（spec 2026-09-09 帧池）。段缺省 = 全默认。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct WsCfg {
    /// 全局并发连接上限：超限 upgrade 直接 503；0 = 不限制。
    pub max_connections: u64,
    /// 每路由 Worker 数（无状态，可小于并发连接数）。
    pub workers_per_route: usize,
    /// 路由连接归零后 Worker 池保活毫秒数（0 = 立即退役；调大吃暖启动收益）。
    pub idle_linger_ms: u64,
    /// 跨实例房间扇出（REF-04，v0.1.140）：true = `ws.broadcast` 本地直投 + broker 中继，
    /// 各实例中继消费按房间扇出本地成员。需要 `broker.kind` 集群后端 + `redis.default`
    /// （缺一启动拒绝——本地 broker/内存 KV 下开旗是假集群）；单实例部署勿开。
    pub rooms_cluster: bool,
}

impl Default for WsCfg {
    fn default() -> Self {
        Self {
            max_connections: 1000,
            workers_per_route: 2,
            idle_linger_ms: 0,
            rooms_cluster: false,
        }
    }
}

/// SQL 执行追踪配置（v0.1.51）：开发期追踪 SQL 执行情况与性能。
///
/// `enabled` 为 `Option<bool>`：None = 依 dev/release 自动（dev 开、release 关）；
/// 显式 `true`/`false` 可强制覆盖。参数默认脱敏（`redact_params: true`）——绝不把
/// 密码/手机号打进日志或画像；关闭脱敏（`false`）仅用于本地排障。
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SqlTraceCfg {
    pub enabled: Option<bool>,
    pub redact_params: bool,
    /// 慢查询阈值（毫秒）：仅 dev 日志按此过滤（0 = 全记）；画像始终记全量。
    pub slow_ms: f64,
    /// 是否写 dev 日志（默认 true）。
    pub to_log: bool,
}

impl Default for SqlTraceCfg {
    fn default() -> Self {
        Self {
            enabled: None,
            redact_params: true,
            slow_ms: 0.0,
            to_log: true,
        }
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub server: ServerCfg,
    /// 挂载表（v0.1.58）：一行 = 一个绝对 URL 前缀 + 一个目录（api/web 恰好其一）。
    /// 校验见 [`validate_mounts`]；目录解析/前缀归一/逐条目 dev-release 判定在
    /// oj/src/app.rs `resolve_mounts`。缺省空（serve 须有 CLI 挂载，否则报错）。
    #[serde(default, deserialize_with = "null_as_default")]
    pub mounts: Vec<MountConf>,
    /// name → DSN（sqlite://…、mysql://…、postgres://… 可混用；seed 三方言启动
    /// 均重放，幂等靠 S006 门禁 + seed.rs 按方言改写——勿再写「仅 sqlite 重放」）。
    #[serde(default, deserialize_with = "null_as_default")]
    pub db: HashMap<String, String>,
    /// name → redis URL（v0.1 warn 后用内存 KV）。
    #[serde(default, deserialize_with = "null_as_default")]
    pub redis: HashMap<String, String>,
    pub tenant: TenantCfg,
    /// None = 不启用鉴权（内置 /auth/* 与 Bearer 守卫均不挂）。
    pub auth: Option<AuthCfg>,
    /// None = 不启用 OIDC。
    pub oidc: Option<OidcSection>,
    /// HTTP 表单 / CAS SSO（v0.1.61）。None = 不启用（JS `sso.providers` 报 not configured）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_sso: Option<HashMap<String, HttpSsoProvider>>,
    /// None = 不启用 blob（blob 全局/上传/下载路由均不挂）。
    pub blob: Option<BlobSection>,
    /// None = 不启用 fs（`fs.*` 全局报 NotCapable）；段存在即 jail 到 root。
    pub fs: Option<FsSection>,
    /// None = 不启用平台特权（`platform` 地基，ojm 批次）：assert_platform /
    /// exec / trusted_paths 全 deny（fail-closed）。段存在即按白名单放行。
    pub platform: Option<PlatformCfg>,
    /// None = 不启用 mail（`mail.*` 全局报 "mail not configured"）；段存在即启用。
    /// 段由 `oj-mail` 插件投递、宿主持白名单校验与附件解析（见 [`SmtpSection`]）。
    pub smtp: Option<SmtpSection>,
    /// None = 不启用 ldap（`ldap.*` 全局报 "ldap not configured"）；段存在即启用。
    /// **一段两用**：整段序列化为 JSON 交给 `oj-ldap` 插件（凭据只走插件）；
    /// 宿主用 `bridge::LdapConfig::from_value` 吃同一份 JSON 做白名单校验与实例选单。
    /// 段为**不透明** map（serde_yaml::Value，见 plugins 段同形）——实例字段的白名单
    /// 归 `LdapConfig::from_value` 独家裁决，未知键装配期 fail-fast（不静默丢弃）。
    pub ldap: Option<serde_yaml::Value>,
    /// None = 不启用 ES（es.* op 报 "es not configured"）。
    /// 命名多源 map：键 = profile 名，CLI `--es <profile>` 选哪个作默认（默认 default）。
    /// 旧单对象写法 `es: { endpoint }` 兼容自动包成 `{ default: {...} }`。
    #[serde(default, deserialize_with = "es_or_default_map")]
    pub es: HashMap<String, EsCfg>,
    /// None = 不启用分布式 broker（事件总线退化为进程内 Bus）。
    /// 命名多源 map：键 = profile 名，CLI `--broker <profile>` 选哪个作默认（默认 default）。
    /// 旧单对象写法 `broker: { kind: kafka }` 兼容自动包成 `{ default: {...} }`。
    #[serde(default, deserialize_with = "broker_or_default_map")]
    pub broker: HashMap<String, BrokerCfg>,
    /// 插件声明（spec「plugins: 统一语义」一段三用）：键 = 要加载的插件名（非空即
    /// 严格模式，只装配列出的插件，沿用清单门禁）；值 = 插件 cfg，非空对象原样透传，
    /// 空对象跳过透传回落轴适配器。缺省/空 map = 扫描模式（加载 plugins_dir 全部）。
    /// 旧 list 写法 `plugins: [a, b]` 废弃（解析报错 fail-fast）。
    #[serde(default, deserialize_with = "null_as_default")]
    pub plugins: HashMap<String, serde_json::Value>,
    /// 命名 MQ 实例（spec 2026-09-07 §3）：kafkas.default = { brokers, group } →
    /// Kafka("default")。值 JSON 透传给 mq 插件（kind 由装配层按段来源注入）。
    /// 段缺省 = 不启用（registry 空 → Kafka/RabbitMQ(name) → undefined）。
    #[serde(default, deserialize_with = "null_as_default")]
    pub kafkas: HashMap<String, serde_json::Value>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub rabbits: HashMap<String, serde_json::Value>,
    /// 长任务池（spec 2026-09-07 §6）：目录约定 task_{name}.* / {name}_task.*；
    /// 缺省段 = 默认值（dir "tasks"，目录不存在 = 无任务，不报错）。
    #[serde(default, deserialize_with = "null_as_default")]
    pub tasks: TasksCfg,
    /// WS 运行时（spec 2026-09-09 帧池）：闸门 / Worker 数 / 空闲退役。
    #[serde(default, deserialize_with = "null_as_default")]
    pub ws: WsCfg,
    /// Worker isolate 执行体（v0.1.149 P0，`work:` 段）：并发度与字节预算，见 `WorkCfg`。
    #[serde(default, deserialize_with = "null_as_default")]
    pub work: WorkCfg,
    /// Chrome/Chromium 集成（REQ-U7a v0.1.153 P4，`chrome:` 段）：可执行文件 / 附加
    /// 参数 / 通道 / 并发上限。段缺省 = 全默认（自动 find_chrome 系统候选查找）；
    /// 形态即 `bridge::cdp::ChromeCfg`（单一事实源）。**进程内以首次装配为准**——
    /// manager 是进程级单例（热更沿用同一实例，profile/会话跨代存活），段变更须
    /// 重启进程生效。
    #[serde(default, deserialize_with = "null_as_default")]
    pub chrome: crate::bridge::cdp::ChromeCfg,
    /// 构造器 LIMIT（v0.1.20）：`default_limit` = 顶层 select 未给 limit 时的隐式值
    /// （默认 100），`max_limit` = 显式 limit 的 clamp 上界（默认 1000，硬顶 100000）。
    /// 两者都在装配期校验（0 / 倒置 / 超硬顶 均 fail-fast）。
    /// **不能塞进 `db:`**——`db` 是 name → DSN 的 map，键即库名。
    #[serde(default, deserialize_with = "null_as_default")]
    pub db_query: crate::bridge::QueryLimits,
    /// db 访问控制策略（v0.1.89，`db_access:` 段）：键 = db 别名，`defaults` 兜底未声明的库。
    /// **与 `db:` 分离**——`db` 是 name → DSN 的 map，键即库名，策略另立一段（L3 动态连接
    /// 可直接复用同一张策略表）。
    #[serde(default, deserialize_with = "null_as_default")]
    pub db_access: crate::bridge::db_policy::DbAccessSection,
    /// 动态数据源登记（L3，v0.1.91，`db_client:` 段）：运行期把 DSN 登记为命名数据源。
    /// `enabled` 默认 false（fail-closed，动态接库是特权能力）；`allow` 复用 db_access
    /// 的 AllowList 四维并集作为登记门；`max_entries` 为 per-process 连接池数上限。
    /// 见 `docs/plans/2026-10-28-db-client-axis-l3.md`。
    #[serde(default, deserialize_with = "null_as_default")]
    pub db_client: crate::bridge::db_policy::DbClientSection,
    /// 跨请求事务会话（L7，v0.1.95，`db_session:` 段）：把事务提升为宿主级、按 id 路由的
    /// 会话，让多步向导跨请求完成。`enabled` 默认 false（fail-closed：长事务占连接、放大
    /// 脏读窗口）；`allow` 复用 db_access 的四维放行表作为会话门。
    /// 见 `docs/plans/2026-10-28-dbx-web-l7-u4-cross-request-tx.md`。
    #[serde(default, deserialize_with = "null_as_default")]
    pub db_session: crate::bridge::db_policy::DbSessionSection,
    /// 任务式导出（U-18，v0.1.104，`db_export:` 段）：并发配额（全局/每主体）、产物字节
    /// 上限、回落硬顶、产物 TTL 与清扫间隔。装配期 validate fail-loud（0/超界点名键）。
    #[serde(default, deserialize_with = "null_as_default")]
    pub db_export: crate::bridge::db_policy::DbExportSection,
    /// 任务式批量导入（REQ-12，v0.1.115，`db_import:` 段）：并发配额（全局/每主体）、
    /// 行/字节上限、默认批大小、任务 TTL 与清扫间隔。装配期 validate fail-loud。
    #[serde(default, deserialize_with = "null_as_default")]
    pub db_import: crate::bridge::db_policy::DbImportSection,
    /// 安全审计（U-9，v0.1.98，`audit:` 段）：统一事件出口 + 进程内有界环形存储。
    /// `enabled` 缺省 **true**（零凭据事件、双限自动清理）；`allow` 缺省不限制
    /// （`audit.query` 的读取门；enabled 且不限制时装配期 warn 提示收紧）。
    #[serde(default, deserialize_with = "null_as_default")]
    pub audit: crate::bridge::db_policy::AuditSection,
    /// 管理面 connector（U-15，`mgmt:` 段）：装配期收编 `axes` 名单里的泛型轴（不进
    /// `axis()` 公开面——特权旁路封堵）；运行期 register/call 走双档 allow。缺省关。
    #[serde(default, deserialize_with = "null_as_default")]
    pub mgmt: crate::bridge::db_policy::MgmtSection,
    /// 预测执行合规网关（REQ-PREDICT，v0.1.145，`predict:` 段）：dataScope 白名单 +
    /// consent 授权表 + 引擎轴收编名。段缺席 = 网关存在但策略为空（一切请求被拒，
    /// fail-closed），见 `bridge::predict::PredictSection`。
    #[serde(default, deserialize_with = "null_as_default")]
    pub predict: crate::bridge::predict::PredictSection,
    /// 向量网关（REQ-HNSW，v0.1.159，`vector:` 段）：collection 白名单 + 维度/数量上限 +
    /// 后端轴收编名。段缺席 = 网关存在但白名单空（一切 collection 被拒，fail-closed），
    /// 见 `bridge::vector::VectorSection`。
    #[serde(default, deserialize_with = "null_as_default")]
    pub vector: crate::bridge::vector::VectorSection,
    /// SQL 执行追踪（v0.1.51）：`enabled` 缺省时 dev 自动开、release 自动关；其余字段见 `SqlTraceCfg`。
    #[serde(default, deserialize_with = "null_as_default")]
    pub db_trace: SqlTraceCfg,
    /// 凭据密封（v0.1.33）：`ENC[...]` 密文的密钥位置。段缺省 = 无私钥
    /// （此时配置里出现 `ENC[...]` 会 fail-fast，见 [`SecretsCfg`]）。
    #[serde(default, deserialize_with = "null_as_default")]
    pub secrets: SecretsCfg,
    /// plugins 目录（相对 config_dir；None = 走 OJ_PLUGINS_DIR > <exe>/plugins > <workspace_root>/bin/plugins 后备）。
    pub plugins_dir: Option<PathBuf>,
    /// 部署期常量（v0.1.25）：`name → string`，handler 经 `vars.get(name)` 读。
    ///
    /// **fail-closed**：未在本段声明的键一律读不到（JS 侧恒 `null`）——平台**没有**
    /// 「读任意 OS env / 读任意 config 键」的通道（旧三层 env 叠加已删，单文件 config
    /// 是唯一真相源）。值只能是**标量**：字符串/数字/布尔都按其 YAML 字面量读成串
    /// （`PORT: 3000` → JS 收到 `"3000"`；`FLAG: true` → `"true"`），嵌套 map/list 在
    /// 解析期报错（本段不是塞 JSON 的地方）。
    #[serde(default, deserialize_with = "null_as_default")]
    pub vars: HashMap<String, String>,
}

/// 与 Config 字段一一对应的顶层键清单。**新增 Config 字段必须同步此表**
///（对账单测 known_top_level_keys_covers_all_typed_fields 防漂移）。
pub fn known_top_level_keys() -> &'static [&'static str] {
    &[
        "server",
        "mounts",
        "db",
        "redis",
        "tenant",
        "auth",
        "oidc",
        "blob",
        "fs",
        "smtp",
        "ldap",
        "es",
        "broker",
        "plugins",
        "plugins_dir",
        "kafkas",
        "rabbits",
        "vars",
        "db_query",
        "db_trace",
        "tasks",
        "secrets",
        "ws",
        "work",
        "chrome",
        "platform",
        "db_access",
        "db_client",
        "db_session",
        "audit",
        "mgmt",
        "predict",
        "vector",
    ]
}

/// 顶层 Value 减去已知键 = 未消费候选。仅对账单测使用（top 本身是全量；
/// 未消费判定见 serve_cmd::unconsumed_sections 内联过滤）。
#[cfg(test)]
fn split_extra(v: &serde_yaml::Value) -> serde_yaml::Value {
    let Some(m) = v.as_mapping() else {
        return serde_yaml::Value::Null;
    };
    let kept: serde_yaml::Mapping = m
        .iter()
        .filter(|(k, _)| {
            !k.as_str()
                .is_some_and(|s| known_top_level_keys().contains(&s))
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    serde_yaml::Value::Mapping(kept)
}

/// load_with_extra 的产物：typed Config + 顶层全量段的 JSON 形（插件 cfg 查找面）。
pub struct LoadedConfig {
    pub config: Config,
    /// 解密后顶层 mapping 的 JSON 形（已知 + 未知段全量；插件 config key 查找面，
    /// 撞宿主已知段名是合法场景——spec Part 3）。
    pub top: serde_json::Value,
}

pub fn load_with_extra(path: &Path, dir: &Path) -> Result<LoadedConfig, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    // 密封值解密发生在 **Value 层**（`Config::deserialize` 之前）：ldap/plugins/kafkas
    // 是不透明 Value，类型层够不着其中的 `bind_pw`；在树上递归替换则全段覆盖且
    // schema 零改动。配置里没有 `ENC[...]` 时完全不碰密钥路径（旧配置逐字节不变）。
    let mut value: serde_yaml::Value =
        serde_yaml::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))?;
    let plain;
    let final_text = if crate::secret::has_sealed(&value) {
        let cfg_path = value
            .get("secrets")
            .and_then(|s| s.get("private_key_path"))
            .and_then(|v| v.as_str());
        let key = crate::secret::load_private_key(cfg_path, dir).map_err(|e| {
            format!(
                "{}: config has ENC[...] sealed values but {e}",
                path.display()
            )
        })?;
        crate::secret::decrypt_tree(&mut value, &key)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        // 解密后**回经文本**再反序列化，而不是 `from_value`：serde_yaml 的 `from_str`
        // 会把裸标量按字面量读成字符串（`vars: {PORT: 3000}` → `"3000"`，该段依赖此
        // 行为），而 `from_value` 对 `Value::Number` 直接报 "invalid type: integer"。
        // 走文本才能与未加密路径逐字节同行为。
        plain = serde_yaml::to_string(&value)
            .map_err(|e| format!("{}: re-serialize after decrypt: {e}", path.display()))?;
        &plain
    } else {
        &text
    };
    // 旧站点键检测（v0.1.58 规则 3）：解密后 Value 树、typed 反序列化之前——
    // `ServerCfg` 无 deny_unknown_fields，typed 层拦不住已删除的旧键（静默忽略）。
    detect_legacy_server_keys(&value).map_err(|e| format!("{}: {e}", path.display()))?;
    let config: Config =
        serde_yaml::from_str(final_text).map_err(|e| format!("parse {}: {e}", path.display()))?;
    // mounts 结构校验（v0.1.58 规则 1/2）：空串 / api+web 双写 / 同类重复 / spa 约束。
    validate_mounts(&config.mounts).map_err(|e| format!("{}: {e}", path.display()))?;
    // 两-pass 的 second pass：同一（解密后）Value 树得**全量**顶层 mapping 的 JSON 形
    //（已知 + 未知段；段值保持 YAML 类型化形态，数字仍是数字——与 typed Config 的裸标量
    // 读串行为分层，互不影响）。全量语义是 spec 裁定：插件自报 config key 可撞宿主已知
    // 段名（config: "redis"），查找面必须含已知段（评审 H2）。
    let top = serde_json::to_value(&value)
        .map_err(|e| format!("{}: top sections: {e}", path.display()))?;
    Ok(LoadedConfig { config, top })
}

/// 配置搜索（v0.1.57）：显式 `-c` > CWD 逐级向上找 config.yaml > `$HOME/.oj/config.yaml`。
/// explicit Some 且文件缺失 → Err；自动搜索未命中 → Ok(None)（调用方回落内置默认 Config）。
pub fn find_path(explicit: Option<&str>) -> Result<Option<PathBuf>, String> {
    match explicit {
        Some(p) => {
            let full = PathBuf::from(p);
            if full.is_file() {
                Ok(Some(full))
            } else {
                Err(format!("config file not found: {}", full.display()))
            }
        }
        None => {
            let cwd = std::env::current_dir()
                .map_err(|e| format!("resolve cwd for config search: {e}"))?;
            for d in cwd.ancestors() {
                let c = d.join("config.yaml");
                if c.is_file() {
                    return Ok(Some(c));
                }
            }
            // HOME 之外再兜 USERPROFILE（Windows 无 HOME）。
            let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
            if let Some(h) = home {
                let c = PathBuf::from(h).join(".oj").join("config.yaml");
                if c.is_file() {
                    return Ok(Some(c));
                }
            }
            Ok(None)
        }
    }
}

/// explicit=None 找默认 config.yaml，缺失静默用默认值；Some 指向缺失文件报错。
pub fn load_from(dir: &Path, explicit: Option<&str>) -> Result<Config, String> {
    let path = match explicit {
        Some(p) => {
            let full = dir.join(p);
            if !full.is_file() {
                return Err(format!("config file not found: {}", full.display()));
            }
            full
        }
        None => {
            let full = dir.join("config.yaml");
            if !full.is_file() {
                return Ok(Config::default());
            }
            full
        }
    };
    load_with_extra(&path, dir).map(|c| c.config)
}

/// "30s"/"500ms" → Duration（沿用旧实现语义）。
pub fn parse_duration(s: &str) -> Result<std::time::Duration, String> {
    let s = s.trim();
    let (num, unit) = s.split_at(s.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(s.len()));
    let n: f64 = num.parse().map_err(|_| format!("invalid duration: {s}"))?;
    let mult = match unit {
        "s" | "sec" | "secs" => 1.0,
        "ms" => 0.001,
        "m" | "min" => 60.0,
        "h" => 3600.0,
        "d" => 86400.0,
        _ => return Err(format!("invalid duration unit: {unit}")),
    };
    Ok(std::time::Duration::from_secs_f64(n * mult))
}

/// blob 直传 PUT 默认上限：1 GiB（office/媒体类大文件的直传面，与 handler 10MB 分开）。
fn default_blob_upload_max_bytes() -> u64 {
    1024 * 1024 * 1024
}

/// 单 isolate 堆限额默认 256 MiB（v0.1.40）。
fn default_js_heap_limit_bytes() -> u64 {
    256 * 1024 * 1024
}

/// 布尔开关的 true 默认。
/// 注：不可复用 `oj::schema::default_true` —— 那会出现 `only-js` 反向依赖 `oj`。
fn default_true() -> bool {
    true
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;
