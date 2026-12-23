//! blob 动态后端注册表（REQ-A，上游 blob 能力包波次 1；方案 docs/upstream-blob-capability-plan.md §3.1）。
//!
//! 运行期命名后端：租户作用域（服务端派生 tenant_id）、宿主侧解封 `secretRef`（明文
//! AK/SK 不回 JS）、SSRF 底线、per-tenant 配额、同名替换。
//!
//! **生命周期**：进程级——装配层（oj/src/app.rs）在插件装配后构造一次（工厂 = 已加载
//! blob 轴 vtable），经 Extras 注入每代 StableState（`exec_sessions` 同款，后端重建型
//! reload 也存活）；进程退出清空。条目里的 `Arc<dyn BlobBackend>` 由 in-flight 请求
//! 持有：替换/注销只是移表，`FfiBlobBackend::Drop→close` 随引用归零惰性释放（不杀在途
//! IO——「unknown handle」只可能落在取消路径，宿主已 free FfiTask，错误无人接收）。
//!
//! **错误信封（R11）**：本模块新增 op 一律 `Ok(JSON)`：
//! `{ok:true, ...}` 或 `{ok:false, error:{code,message}}`；JS 面（bootstrap.js）解析
//! 后者并 throw 带 `.code` 属性的 Error。可预期失败不走 op Err 路径。

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use deno_core::{OpState, op2};
use deno_error::JsErrorBox;

use super::blob::BlobBackend;
use super::{BridgeResult, ReqState, StableState};

/// (tenant_id, name) 作用域键；None = 无租户部署的共享名空间。
type ScopeKey = (Option<String>, String);

/// 动态后端工厂：生产 = blob 轴插件 vtable（connect→FfiBlobBackend）；测试可注入
/// stub（不触网即可全量验证注册/替换/租户隔离/ping 分类逻辑）。
#[async_trait]
pub trait DynamicBlobFactory: Send + Sync {
    async fn connect(&self, name: &str, cfg_json: &str) -> BridgeResult<Arc<dyn BlobBackend>>;
}

/// 生产工厂：包 `plugin_loader::blob_backend_connect`（vtable 为 'static dlsym 指针）。
pub struct PluginBlobFactory {
    pub vt: &'static oj_plugin_ffi::BlobBackendVtable,
}

#[async_trait]
impl DynamicBlobFactory for PluginBlobFactory {
    async fn connect(&self, name: &str, cfg_json: &str) -> BridgeResult<Arc<dyn BlobBackend>> {
        super::plugin_loader::blob_backend_connect(self.vt, name, cfg_json)
            .await
            .map_err(Into::into)
    }
}

/// 注册表旋钮（blob: 段；blob 段整段 restart_pending——进程内冻结，重启生效）。
#[derive(Clone, Debug)]
pub struct BlobDynamicCfg {
    /// `blob.allow_dynamic_backends`（默认 false；关闭时四接口结构化 not_supported）。
    pub allow: bool,
    /// `blob.max_dynamic_backends`：**per-tenant** 上限（跨租户互不挤占）。
    pub max_per_tenant: usize,
    /// `blob.dynamic_deny_private_endpoints`：拒绝 RFC1918 私网端点的部署级开关
    /// （默认 false = 允许自建 MinIO；loopback/链路本地/云 metadata 恒拒，无开关）。
    pub deny_private: bool,
}

impl BlobDynamicCfg {
    pub fn from_section(allow: bool, max_per_tenant: usize, deny_private: bool) -> Self {
        Self {
            allow,
            max_per_tenant: max_per_tenant.max(1),
            deny_private,
        }
    }
}

/// 单条动态后端。`seq` 为进程内单调计数器（并发同名 register 按 last-writer-wins
/// 落表，胜者锁序非调用序——「创建时间」语义禁止用墙钟，见方案 §3.1）。
pub struct DynamicEntry {
    pub backend: Arc<dyn BlobBackend>,
    pub driver: String,
    pub bucket: String,
    pub seq: u64,
}

pub struct BlobDynamicRegistry {
    inner: Mutex<HashMap<ScopeKey, DynamicEntry>>,
    next_seq: AtomicU64,
    /// 注册入口（None = 无 blob 轴插件）；blob: 段旋钮冻结在构造期。
    factory: Option<Arc<dyn DynamicBlobFactory>>,
    cfg: BlobDynamicCfg,
    // 部署私钥句柄不进注册表：secretRef 解封由 op 层从 StableState.secret_keys 预取传入
    // （解封是 op 语义，不是注册表语义；避免 Arc 循环持有）。
}

#[allow(clippy::new_without_default)]
impl BlobDynamicRegistry {
    pub fn new(factory: Option<Arc<dyn DynamicBlobFactory>>, cfg: BlobDynamicCfg) -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            next_seq: AtomicU64::new(0),
            factory,
            cfg,
        }
    }

    pub fn cfg(&self) -> &BlobDynamicCfg {
        &self.cfg
    }

    /// 禁用缺省（`oj test` / 嵌入式直构造 / 单测）：无工厂 + allow=false——
    /// register 族全部 not_supported / plugin_missing，静态后端不受影响。
    pub fn disabled() -> Arc<Self> {
        Arc::new(Self::new(
            None,
            BlobDynamicCfg {
                allow: false,
                max_per_tenant: 20,
                deny_private: false,
            },
        ))
    }

    /// 解析（backend_named 动态臂）：只查当前租户名空间；缺失返回 None
    /// （调用方给「已注销/未注册」文案，不沿用静态「config missing」）。
    pub fn get(&self, tenant: Option<&str>, name: &str) -> Option<Arc<dyn BlobBackend>> {
        self.inner
            .lock()
            .unwrap()
            .get(&(tenant.map(str::to_string), name.to_string()))
            .map(|e| e.backend.clone())
    }

    /// 注册（幂等替换）。quota 复查在插入临界区内（connect 在锁外跑——慢网络不持锁；
    /// 超限则丢弃刚建的后端并报 quota_exceeded，FFI 后端 Drop→close 释放插件句柄）。
    /// 成功返回本次写入的 seq（并发 register 的可观测写入序）。
    pub fn register(
        &self,
        tenant: Option<&str>,
        name: &str,
        backend: Arc<dyn BlobBackend>,
        driver: &str,
        bucket: &str,
    ) -> Result<u64, (String, String)> {
        let key = (tenant.map(str::to_string), name.to_string());
        let mut m = self.inner.lock().unwrap();
        let per_tenant = m
            .iter()
            .filter(|((t, _), _)| t.as_deref() == tenant)
            .count();
        let replacing = m.contains_key(&key);
        if !replacing && per_tenant >= self.cfg.max_per_tenant {
            drop(backend); // 超限即释放（FFI 后端 close 插件句柄）
            return Err((
                "quota_exceeded".into(),
                format!(
                    "blob.register: per-tenant limit reached ({}/{})",
                    per_tenant, self.cfg.max_per_tenant
                ),
            ));
        }
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst) + 1;
        m.insert(
            key,
            DynamicEntry {
                backend,
                driver: driver.to_string(),
                bucket: bucket.to_string(),
                seq,
            },
        );
        Ok(seq)
    }

    /// 注销。显式 not_found（防错字静默——管理面优于幂等）。
    pub fn unregister(&self, tenant: Option<&str>, name: &str) -> Result<(), (String, String)> {
        let key = (tenant.map(str::to_string), name.to_string());
        self.inner
            .lock()
            .unwrap()
            .remove(&key)
            .map(|_| ())
            .ok_or_else(|| {
                (
                    "not_found".into(),
                    format!("blob.unregister: backend '{name}' is not registered"),
                )
            })
    }

    /// 当前租户名空间的注册清单（按 seq 升序）。
    pub fn list(&self, tenant: Option<&str>) -> Vec<(String, String, String, u64)> {
        let mut rows: Vec<(String, String, String, u64)> = self
            .inner
            .lock()
            .unwrap()
            .iter()
            .filter(|((t, _), _)| t.as_deref() == tenant)
            .map(|((_, n), e)| (n.clone(), e.driver.clone(), e.bucket.clone(), e.seq))
            .collect();
        rows.sort_by_key(|r| r.3);
        rows
    }
}

// ---- SSRF 底线（评审裁决：loopback/链路本地/云 metadata 恒拒；RFC1918 部署级 deny 开关）----

/// endpoint 校验。无 endpoint（厂商默认端点）直接放行。
/// 返回 Err = (code, message) 信封对。
pub fn check_endpoint(endpoint: &str, deny_private: bool) -> Result<(), (String, String)> {
    if endpoint.is_empty() {
        return Ok(());
    }
    // 手解析 scheme://host[:port]（仓库无 url crate 依赖；判类别不需要完整解析）。
    let (scheme, rest) = match endpoint.split_once("://") {
        Some((s, r)) => (s.to_ascii_lowercase(), r),
        None => {
            return Err((
                "param".into(),
                "blob.register: endpoint must include a scheme (http:// or https://)".into(),
            ));
        }
    };
    if scheme != "http" && scheme != "https" {
        return Err((
            "param".into(),
            format!("blob.register: endpoint scheme '{scheme}://' not allowed (http/https only)"),
        ));
    }
    let mut host = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    // 剥 :port 与 IPv6 方括号（S3 端点主流为 host[:port]；[::1] 形式剥括号后归一）。
    if let Some(p) = host.rfind(':') {
        // 只剥「最后一段是纯数字端口」的情形，IPv6 无方括号误伤有限（恒拒类逐字比对）。
        if host[p + 1..].chars().all(|c| c.is_ascii_digit()) && !host[p + 1..].is_empty() {
            host.truncate(p);
        }
    }
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.is_empty() {
        return Err((
            "param".into(),
            "blob.register: endpoint host is empty".into(),
        ));
    }
    // 恒拒类：loopback / 链路本地 / 云 metadata（永不 opt-out——SSRF 读原语直指宿主本机
    // 与云角色凭据；AWS IMDS v4=169.254.169.254 落 link_local，v6=fd00:ec2::254 点名）。
    if host == "localhost" || host == "0.0.0.0" || host == "::" || host == "[::]" {
        return Err((
            "ssrf".into(),
            format!("blob.register: endpoint host '{host}' is not allowed (loopback)"),
        ));
    }
    // 规范 parse 之外再过 inet_aton 语义归一："127.1"/"0x7f000001"/"2130706433"/
    // "0177.0.0.1" 等形态 getaddrinfo 会解析回 IPv4，IpAddr::parse 却不认——不拦则
    // loopback 恒拒被绕过。
    if let Some(ip) = host
        .parse::<std::net::IpAddr>()
        .ok()
        .or_else(|| inet_aton(host))
    {
        let always_denied = match ip {
            std::net::IpAddr::V4(v4) => {
                v4.is_loopback() || v4.is_link_local() || v4.is_unspecified()
            }
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback() || v6.is_unspecified() || is_aws_imds_v6(v6)
            }
        };
        if always_denied {
            return Err((
                "ssrf".into(),
                format!(
                    "blob.register: endpoint host '{host}' is not allowed (loopback/link-local/metadata)"
                ),
            ));
        }
        // RFC1918 / ULA：部署级 deny 开关管（自建 MinIO 合法占用私网，默认放行）。
        if deny_private && ip_is_private(ip) {
            return Err((
                "ssrf".into(),
                format!(
                    "blob.register: endpoint host '{host}' is private (blob.dynamic_deny_private_endpoints=true)"
                ),
            ));
        }
    }
    // 域名（非 IP）：不做解析期拦截。公网 30x 跳内网的残留缺口：插件签名 REST 面
    // （rest.rs shared_client）已禁重定向；object_store 数据面（get/put/list，0.11
    // ClientOptions 无 redirect 旋钮）仍跟随 reqwest 默认重定向——升级路径 = object_store
    // 暴露 redirect policy 或自管 client。DNS rebinding 属部署级 egress 管控，本层不做。
    Ok(())
}

fn is_aws_imds_v6(v6: std::net::Ipv6Addr) -> bool {
    v6 == "fd00:ec2::254".parse::<std::net::Ipv6Addr>().unwrap_or(v6)
}

/// inet_aton(3) 语义的非规范 IPv4 解析：1~4 个 `.` 段，每段支持 0x 十六进制 /
/// 前导 0 八进制 / 十进制；末段填满剩余字节（"127.1"→127.0.0.1，"0x7f000001"→
/// 127.0.0.1）。非数字形态（真域名）返回 None 落回域名分支。
fn inet_aton(host: &str) -> Option<std::net::IpAddr> {
    if host.is_empty() || !host.chars().all(|c| c.is_ascii_alphanumeric() || c == '.') {
        return None;
    }
    let mut parts: Vec<u64> = Vec::new();
    for seg in host.split('.') {
        if seg.is_empty() {
            return None;
        }
        let (radix, digits) =
            if let Some(h) = seg.strip_prefix("0x").or_else(|| seg.strip_prefix("0X")) {
                (16, h)
            } else if seg.len() > 1 && seg.starts_with('0') {
                (8, &seg[1..])
            } else {
                (10, seg)
            };
        let v = u64::from_str_radix(if digits.is_empty() { "0" } else { digits }, radix).ok()?;
        parts.push(v);
    }
    if parts.len() > 4 {
        return None;
    }
    let (last, init) = parts.split_last()?;
    let mut addr: u64 = 0;
    for (i, p) in init.iter().enumerate() {
        if *p > 0xff {
            return None;
        }
        addr |= p << (24 - 8 * i);
    }
    // 末段占剩余字节：1 段→32 bit，2 段→24，3 段→16，4 段→8。
    let last_bits = 8 * (5 - parts.len()) as u32;
    if *last >= (1u64 << last_bits) {
        return None;
    }
    addr |= last;
    Some(std::net::IpAddr::V4(std::net::Ipv4Addr::from(addr as u32)))
}

fn ip_is_private(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_private(),
        std::net::IpAddr::V6(v6) => v6.is_unique_local(),
    }
}

// ---- op 层（tenant/keys 在同步段从 OpState 取——借用不过 await）----

/// 寄给插件的 cfg JSON（S3Cfg snake_case 契约；dynamic:true = 插件收紧超时/重试）。
fn plugin_cfg_json(
    v: &serde_json::Value,
    secret_key: Option<String>,
) -> Result<String, (String, String)> {
    let bucket = v["bucket"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            (
                "param".to_string(),
                "blob.register: bucket is required".to_string(),
            )
        })?;
    let credentials = &v["credentials"];
    let obj = serde_json::json!({
        "driver": "s3",
        "endpoint": v["endpoint"].as_str().unwrap_or(""),
        "bucket": bucket,
        "region": v["region"].as_str().unwrap_or(""),
        "access_key": credentials["accessKey"].as_str().unwrap_or(""),
        "secret_key": secret_key
            .unwrap_or_else(|| credentials["secretKey"].as_str().unwrap_or("").to_string()),
        "session_token": credentials["sessionToken"].as_str().unwrap_or(""),
        "path_style": v["pathStyle"].as_bool().unwrap_or(false),
        "dynamic": true,
    });
    Ok(obj.to_string())
}

fn scope_of(state: &mut OpState) -> (Option<String>, bool, Arc<StableState>) {
    let st = state.borrow::<Arc<StableState>>().clone();
    let tenant = state.borrow::<ReqState>().req.tenant_id.clone();
    let anonymous = state.borrow::<ReqState>().req.anonymous;
    (tenant, anonymous, st)
}

/// blob.register(name, cfg) → `{ok:true, seq}`。tenant/keys 同步段预取（借还不过 await）。
#[op2]
#[string]
pub async fn op_blob_register(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
    #[string] cfg: String,
) -> Result<String, JsErrorBox> {
    let (tenant, anonymous, st) = scope_of(&mut state.borrow_mut());
    let reg = st.blob_dynamic.clone();
    let secret_keys = st.secret_keys.clone();
    // 静态名遮蔽防护（R2）：动态注册禁撞静态后端名（含 "default"，blob.rs 特判分支）。
    if st.blobs.get(&name).is_some() {
        return Ok(envelope_err(
            "name_conflict",
            format!(
                "blob.register: name '{name}' is taken by a static backend (config blob.backends)"
            ),
        ));
    }
    Ok(register_inner(reg, secret_keys, tenant.as_deref(), anonymous, &name, &cfg).await)
}

/// 注册主流程（独立函数便于测试直调——不经 OpState/JsRuntime）。
async fn register_inner(
    reg: Arc<BlobDynamicRegistry>,
    secret_keys: Option<Arc<crate::secret::RuntimeKeys>>,
    tenant: Option<&str>,
    anonymous: bool,
    name: &str,
    cfg: &str,
) -> String {
    let fail = |c: &str, m: String| envelope_err(c, m);
    if !reg.cfg().allow {
        return fail(
            "not_supported",
            "blob.register: dynamic backends are disabled (config blob.allow_dynamic_backends)"
                .into(),
        );
    }
    if anonymous {
        return fail(
            "not_supported",
            "blob.register: anonymous requests cannot register backends".into(),
        );
    }
    if name.is_empty() || name == "default" {
        return fail(
            "name_conflict",
            format!("blob.register: name '{name}' is reserved"),
        );
    }
    let v: serde_json::Value = match serde_json::from_str(cfg) {
        Ok(v) => v,
        Err(e) => return fail("param", format!("blob.register: bad cfg JSON: {e}")),
    };
    if v["driver"].as_str().unwrap_or("") != "s3" {
        return fail(
            "not_supported",
            format!(
                "blob.register: driver '{}' not supported (only 's3')",
                v["driver"].as_str().unwrap_or("")
            ),
        );
    }
    if let Err((c, m)) =
        check_endpoint(v["endpoint"].as_str().unwrap_or(""), reg.cfg().deny_private)
    {
        return fail(&c, format!("blob.register: {m}"));
    }
    let secret_key = {
        let secret_ref = v["credentials"]["secretRef"].as_str().unwrap_or("");
        if secret_ref.is_empty() {
            None
        } else {
            match unlock_secret_ref(secret_keys.as_ref(), secret_ref) {
                Ok(s) => Some(s),
                Err((c, m)) => return fail(&c, m),
            }
        }
    };
    let cfg_json = match plugin_cfg_json(&v, secret_key) {
        Ok(s) => s,
        Err((c, m)) => return fail(&c, m),
    };
    let bucket = v["bucket"].as_str().unwrap_or("").to_string();
    // 工厂 connect 在锁外（慢网络）；配额复查在插入临界区（register 内）。
    let backend = match &reg.factory {
        Some(f) => match f.connect(name, &cfg_json).await {
            Ok(b) => b,
            Err(e) => return fail("backend", format!("blob.register: {e}")),
        },
        None => {
            return fail(
                "plugin_missing",
                "blob.register: no blob plugin loaded (blob axis missing)".into(),
            );
        }
    };
    match reg.register(tenant, name, backend, "s3", &bucket) {
        Ok(seq) => serde_json::json!({"ok": true, "seq": seq}).to_string(),
        Err((c, m)) => fail(&c, m),
    }
}

/// secretRef（`ENC[...]`）解封（`op_secret_open` 同源内核路径；SECRET_OPEN 审计随
/// `secret.open` JS 面已有，此处为宿主侧解封，审计以 register 事件覆盖）。
fn unlock_secret_ref(
    keys: Option<&Arc<crate::secret::RuntimeKeys>>,
    token: &str,
) -> Result<String, (String, String)> {
    let keys = keys.ok_or_else(|| {
        (
            "secret".into(),
            "blob.register: secretRef requires a decryption key (OJ_SECRET_KEY / secrets.private_key_path)".into(),
        )
    })?;
    let priv_key = keys.priv_key.as_ref().ok_or_else(|| {
        (
            "secret".into(),
            "blob.register: secretRef requires the deployment private key".into(),
        )
    })?;
    crate::secret::open_pem(priv_key, token).map_err(|e| ("secret".into(), e))
}

pub fn envelope_err(code: &str, message: String) -> String {
    serde_json::json!({"ok": false, "error": {"code": code, "message": message}}).to_string()
}

/// 插件错误类别前缀（方案 §4 契约）→ 信封码。detail 保留（已由插件脱敏）。
pub fn prefixed_err_envelope(err: String) -> String {
    let (code, detail) = match err.split_once(' ') {
        Some((p, rest)) if p.starts_with("blob:") => (p.trim_start_matches("blob:"), rest),
        _ => ("backend", err.as_str()),
    };
    let code = match code {
        "notfound:" => "not_found",
        "nobucket:" => "nobucket",
        "auth:" => "auth",
        "throttled:" => "throttled",
        "net:" => "net",
        "not_supported:" => "not_supported",
        "param:" => "param",
        _ => "backend",
    };
    envelope_err(code, detail.to_string())
}

#[op2]
#[string]
pub fn op_blob_unregister(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
) -> Result<String, JsErrorBox> {
    let (tenant, _anonymous, st) = scope_of(&mut state.borrow_mut());
    Ok(match st.blob_dynamic.unregister(tenant.as_deref(), &name) {
        Ok(()) => serde_json::json!({"ok": true}).to_string(),
        Err((c, m)) => envelope_err(&c, m),
    })
}

/// blob.ping(name) → `{ok:true, result:{ok, latencyMs?, error?}}`。
/// 探测 = get 探测 key（无写无泄漏）；错误分类经插件前缀契约（模块 §4）；ok 判据 =
/// reachable/notfound；nobucket/auth/throttled/net → ok:false。
#[op2]
#[string]
pub async fn op_blob_ping(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
) -> Result<String, JsErrorBox> {
    let (tenant, _anonymous, st) = scope_of(&mut state.borrow_mut());
    let backend = match st.blob_dynamic.get(tenant.as_deref(), &name) {
        Some(b) => b,
        None => {
            return Ok(envelope_err(
                "not_found",
                format!("blob.ping: backend '{name}' is not registered"),
            ));
        }
    };
    static PING_SEQ: AtomicU64 = AtomicU64::new(0);
    let probe = format!(
        ".oj-ping/{}-{}-{}",
        std::process::id(),
        PING_SEQ.fetch_add(1, Ordering::SeqCst) + 1,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    );
    let t0 = Instant::now();
    let ping = match backend.get(&probe).await {
        Ok(_) => serde_json::json!({"ok": true, "latencyMs": t0.elapsed().as_millis() as u64}),
        Err(e) => {
            let latency = t0.elapsed().as_millis() as u64;
            let (ping_ok, err) = classify_ping_error(&e.to_string());
            if ping_ok {
                serde_json::json!({"ok": true, "latencyMs": latency})
            } else {
                serde_json::json!({"ok": false, "latencyMs": latency, "error": err})
            }
        }
    };
    Ok(serde_json::json!({"ok": true, "result": ping}).to_string())
}

/// ping 错误分类（前缀契约见方案 §4；无前缀 = 保守 net）。返回 (ping_ok, 脱敏文案)。
pub fn classify_ping_error(err: &str) -> (bool, String) {
    if err.starts_with("blob:notfound:") {
        (true, String::new()) // key 不存在 = 端点可达 + 凭据可读
    } else if err.starts_with("blob:nobucket:") {
        (false, "bucket not found".into())
    } else if err.starts_with("blob:auth:") {
        (false, "authentication failed".into())
    } else if err.starts_with("blob:throttled:") {
        (false, "throttled".into())
    } else {
        // net / 无前缀：detail 可能含 endpoint/query，只留类别。
        (false, "unreachable".into())
    }
}

/// blob.listRegistered() → `{ok:true, backends:[{name,driver,bucket,seq}]}`（仅本租户）。
#[op2]
#[string]
pub fn op_blob_list_registered(state: Rc<RefCell<OpState>>) -> Result<String, JsErrorBox> {
    let (tenant, _anonymous, st) = scope_of(&mut state.borrow_mut());
    let rows: Vec<serde_json::Value> = st
        .blob_dynamic
        .list(tenant.as_deref())
        .into_iter()
        .map(|(name, driver, bucket, seq)| {
            serde_json::json!({"name": name, "driver": driver, "bucket": bucket, "seq": seq})
        })
        .collect();
    Ok(serde_json::json!({"ok": true, "backends": rows}).to_string())
}

#[cfg(test)]
#[path = "blob_dynamic_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "blobdyn_cov7_tests.rs"]
mod cov7;
