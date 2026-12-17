//! oj-blob-s3：blob 轴 s3 cdylib 插件（Task 4.2；S3Blob 自 core blob.rs 迁入）。
//! 迁移决策同 db 插件（spec §3 插件自包含）：valid_key/os_path 逐字复制自 core，
//! 行为与下线前的 S3Blob 对齐（bucket/region 必填 fail-fast、url = GET presign 15min、
//! content_type 恒 None——S3 侧对象自身元数据负责）。
//!
//! cfg 契约：init cfg = `{}`；每后端的 connect(name, cfg) 收 BlobCfg JSON
//! （driver/root 忽略；endpoint/access_key/secret_key 可选，path_style 默认 false）。
//! 句柄约定：connect 分配 handle（AtomicU64），close 释放。

use object_store::aws::{AmazonS3, AmazonS3Builder};
use object_store::path::Path;
use oj_plugin_ffi::{
    ABI_VERSION, BlobBackendVtable, FfiFuture, HostContext, PluginDescriptor, RArc, RBytes,
    RResult, RString,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

mod ops_admin;
mod ops_object;
mod rest;

/// 插件侧配置视图（= core config::BlobCfg 的 JSON；serde 只取插件关心的字段）。
/// REQ-A v0.1.147 增 `session_token`（STS 临时凭据）与 `dynamic`（宿主动态注册：
/// 收紧超时/重试——object_store 默认重试预算 1000s，坏端点会占死 2-worker 插件
/// runtime，全进程 blob 轴放大排队）。
#[derive(Deserialize, Serialize, Default, Clone)]
#[serde(default)]
struct S3Cfg {
    driver: String,
    root: String,
    endpoint: Option<String>,
    bucket: Option<String>,
    region: Option<String>,
    access_key: Option<String>,
    secret_key: Option<String>,
    session_token: Option<String>,
    path_style: bool,
    dynamic: bool,
}

/// 插件共享状态（进程级单例，init 建立）。
struct BlobPluginState {
    rt: tokio::runtime::Runtime,
    /// handle → (store, cfg)：cfg 随句柄保留——REST 族（REQ-B/C/F 的
    /// buckets/versioning/multipart-complete 等 object_store 不覆盖的调用）要凭据。
    stores: Mutex<HashMap<u64, (Arc<AmazonS3>, S3Cfg)>>,
    /// ABI 10 流式上传会话（upload_id → 会话；会话体 tokio Mutex 独占，chunk 跨 await）。
    uploads: Mutex<HashMap<u64, Arc<tokio::sync::Mutex<PutStream>>>>,
    next_handle: AtomicU64,
    next_upload: AtomicU64,
}

/// 流式上传会话：object_store MultipartUpload + ≥8 MiB 定长 part 缓冲
/// （S3 除末块外要求 ≥5 MiB，R2 类还要求等长——定长 8 MiB 兼容两者）。
struct PutStream {
    upload: Box<dyn object_store::MultipartUpload>,
    buf: Vec<u8>,
}

/// 单 part 大小（S3 下限 5 MiB；8 MiB 留出等长兼容余量）。
const PART_SIZE: usize = 8 * 1024 * 1024;

static PLUGIN: OnceLock<BlobPluginState> = OnceLock::new();

fn state() -> &'static BlobPluginState {
    PLUGIN.get().expect("oj-blob-s3: init not called")
}

// ---- FfiFuture 桥（统一走 oj-plugin-ffi 的 catch_unwind 安全工厂：spawn_ffi_future / catch_future）----

// ---- s3 逻辑（迁自 core S3Blob + blob.rs 的 key 校验，语义对齐）----

/// key 白名单：'/' 分段，每段非空、非 `.`/`..`、不含 `\`/`\0`；整串非空、不以 `/` 开头。
fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && !key.starts_with('/')
        && key
            .split('/')
            .all(|s| !s.is_empty() && s != "." && s != ".." && !s.contains(['\\', '\0']))
}

fn os_path(key: &str) -> Result<Path, String> {
    // Path::parse（逐字存储）而非 Path::from——后者会把非 ASCII 与 '%' 再编码一次
    // （REQ-H：物理 key 变成 %E4%B8%AD 形态，与 rest.rs 签名面的单次 uri_encode
    // 口径分裂）。parse 口径下 object_store 面与签名面都以原始逻辑 key 对齐，
    // 物理 key = 标准单次编码。valid_key 已拒空段/`.`/`..`，parse 的额外拒绝
    // （控制字符）更严，同口径报错。
    if !valid_key(key) {
        return Err(format!("invalid blob key '{key}'"));
    }
    Path::parse(key).map_err(|e| format!("invalid blob key '{key}': {e}"))
}

/// REQ-A v0.1.147 错误类别前缀（blob 轴契约：宿主不猜字符串——分类在插件侧完成）。
/// 契约：`blob:notfound:`（404 NoSuchKey）/ `blob:nobucket:`（404 NoSuchBucket）/
/// `blob:auth:`（401/403 族）/ `blob:throttled:`（5xx/SlowDown）/ `blob:net:`（连接类）。
/// 同时脱敏：剥 URL query（uploadId/签名参数不进错误文本与日志）。
fn blob_err(op: &str, e: object_store::Error) -> String {
    use object_store::Error as OE;
    let cat = match &e {
        OE::NotFound { .. } => "blob:notfound:",
        _ => {
            let s = e.to_string();
            let low = s.to_ascii_lowercase();
            if s.contains("NoSuchBucket") {
                "blob:nobucket:"
            } else if [
                "401",
                "403",
                "AccessDenied",
                "InvalidAccessKeyId",
                "SignatureDoesNotMatch",
                "forbidden",
                "unauthorized",
            ]
            .iter()
            .any(|k| low.contains(&k.to_ascii_lowercase()))
            {
                "blob:auth:"
            } else if ["SlowDown", "503", "Throttl", "RequestTimeout"]
                .iter()
                .any(|k| s.contains(k))
            {
                "blob:throttled:"
            } else {
                "blob:net:"
            }
        }
    };
    format!("{cat} {op}: {}", scrub(&e.to_string()))
}

/// 剥空白分隔 token 里的 query（`http://…?uploadId=…` → `http://…?`）——
/// uploadId 与签名参数不进错误文本（REQ-F 句柄敏感契约）。
fn scrub(s: &str) -> String {
    s.split_whitespace()
        .map(|w| match w.find('?') {
            Some(i) => format!("{}?", &w[..i]),
            None => w.to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// upload_url 响应信封。必须走 serde_json 构造：URL 含非 ASCII 时 Rust `{:?}` 产出
/// `\u{…}` 转义（非 JSON），宿主 `JSON.parse` 直接炸。
fn upload_url_envelope(u: &str) -> Vec<u8> {
    serde_json::json!({ "url": u }).to_string().into_bytes()
}

/// 配置校验 + 建 store（bucket/region 必填 fail-fast；endpoint/access_key/secret_key 可选）。
/// `dynamic=true`（REQ-A 宿主动态注册）收紧超时/重试：object_store 默认重试预算
/// retry_timeout=1000s / max_retries=10，坏端点会占死 2-worker 插件 runtime、全进程
/// blob 轴放大排队（分布式评审 §3.1）——动态 handle 收敛到 30s 总超时 + 2 次重试。
fn build_store(c: &S3Cfg) -> Result<Arc<AmazonS3>, String> {
    use object_store::ClientOptions;
    use object_store::RetryConfig;
    let bucket = c
        .bucket
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "blob s3: bucket required".to_string())?;
    let region = c
        .region
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "blob s3: region required".to_string())?;
    let mut b = AmazonS3Builder::new()
        .with_bucket_name(bucket)
        .with_region(region)
        // 默认 virtual-hosted 风格；path_style（MinIO/自建）切回。
        .with_virtual_hosted_style_request(!c.path_style);
    if c.dynamic {
        // 注：object_store 0.11 ClientOptions 无 redirect policy 旋钮——动态端点
        // 30x 跳私网的缺口只在签名 REST 面（rest.rs 禁重定向）被堵，数据面仍跟随
        // reqwest 默认重定向（见宿主 blob_dynamic::check_endpoint 注释）。
        b = b
            .with_retry(RetryConfig {
                backoff: Default::default(),
                max_retries: 2,
                retry_timeout: std::time::Duration::from_secs(30),
            })
            .with_client_options(
                ClientOptions::new()
                    .with_timeout(std::time::Duration::from_secs(30))
                    .with_connect_timeout(std::time::Duration::from_secs(10)),
            );
    }
    if let Some(e) = c.endpoint.as_deref().filter(|s| !s.is_empty()) {
        // object_store 默认 allow_http=false → reqwest 客户端 https_only(true)，
        // 明文端点会在「建请求」阶段被拒（builder error for url，0 retries）。
        // sample/config.yaml 的 MinIO 示例就是 http 端点 → 按 scheme 显式放开。
        if e.starts_with("http://") {
            b = b.with_allow_http(true);
        }
        b = b.with_endpoint(e);
    }
    if let Some(k) = c.access_key.as_deref().filter(|s| !s.is_empty()) {
        b = b.with_access_key_id(k);
    }
    if let Some(k) = c.secret_key.as_deref().filter(|s| !s.is_empty()) {
        b = b.with_secret_access_key(k);
    }
    if let Some(k) = c.session_token.as_deref().filter(|s| !s.is_empty()) {
        b = b.with_token(k);
    }
    Ok(Arc::new(
        b.build().map_err(|e| format!("blob s3 build: {e}"))?,
    ))
}

// ---- ABI 14 do_*（签名 REST 面；XML 提取 + 错误分类走 rest.rs，金样本单测锁定）----

/// GET ?versions 响应 → 指定 key 的版本行（lastModifiedMs 倒序）。`prefix=key` 是
/// 前缀匹配，必须按 Key == key 精确过滤——否则 versions("a") 会混入 "ab"/"a/old.txt"
/// 等共享前缀 key 的版本。
fn version_rows(text: &str, key: &str) -> Vec<serde_json::Value> {
    let mut rows: Vec<(u64, serde_json::Value)> = Vec::new();
    for r in rest::xml_entries(
        text,
        "Version",
        &[
            "Key",
            "VersionId",
            "IsLatest",
            "LastModified",
            "Size",
            "ETag",
        ],
    ) {
        if r[0].as_deref() != Some(key) {
            continue;
        }
        let lm = rest::iso8601_to_ms(&r[3].clone().unwrap_or_default());
        rows.push((
            lm,
            serde_json::json!({
                "versionId": r[1].clone().unwrap_or_default(),
                "isLatest": r[2].as_deref() == Some("true"),
                "lastModifiedMs": lm,
                "size": r[4].as_ref().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0),
                "etag": r[5].as_ref().map(|e| e.trim_matches('"').to_string()),
            }),
        ));
    }
    for r in rest::xml_entries(
        text,
        "DeleteMarker",
        &["Key", "VersionId", "IsLatest", "LastModified"],
    ) {
        if r[0].as_deref() != Some(key) {
            continue;
        }
        let lm = rest::iso8601_to_ms(&r[3].clone().unwrap_or_default());
        rows.push((
            lm,
            serde_json::json!({
                "versionId": r[1].clone().unwrap_or_default(),
                "isLatest": r[2].as_deref() == Some("true"),
                "lastModifiedMs": lm,
                "size": 0,
                "isDeleteMarker": true,
            }),
        ));
    }
    rows.sort_by_key(|r| std::cmp::Reverse(r.0));
    rows.into_iter().map(|(_, v)| v).collect()
}

/// HTTP 日期（`Wed, 21 Oct 2015 07:28:00 GMT`）→ epoch ms（HEAD last-modified；解析
/// 失败 = 0）。
fn parse_http_date_ms(s: &str) -> u64 {
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let parts: Vec<&str> = s.split_whitespace().collect();
    // [day-name, day, month, year, HH:MM:SS, GMT]
    if parts.len() < 5 {
        return 0;
    }
    let d: u64 = parts[1].parse().unwrap_or(0);
    let m = months
        .iter()
        .position(|x| *x == parts[2])
        .map(|i| i as i64 + 1)
        .unwrap_or(1);
    let y: i64 = parts[3].parse().unwrap_or(1970);
    let t: Vec<u64> = parts[4].split(':').filter_map(|x| x.parse().ok()).collect();
    if t.len() < 3 {
        return 0;
    }
    // days_from_civil
    let (yy, mo) = (
        if m <= 2 { y - 1 } else { y },
        if m > 2 { m - 3 } else { m + 9 },
    );
    let era = if yy >= 0 { yy } else { yy - 399 } / 400;
    let yoe = yy - era * 400;
    let doy = (153 * mo + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    ((days * 86_400 + t[0] as i64 * 3600 + t[1] as i64 * 60 + t[2] as i64) as u64) * 1000
}

// ---- vtable（同步签名返回 FfiFuture；connect 产 handle，close 释放）----

extern "C" fn connect(name: RString, cfg: RString) -> FfiFuture {
    oj_plugin_ffi::catch_future(|| {
        let st = state();
        oj_plugin_ffi::spawn_ffi_future(&st.rt, async move {
            let cfg: S3Cfg =
                serde_json::from_str(&cfg[..]).map_err(|e| format!("blob s3: bad cfg: {e}"))?;
            let store = build_store(&cfg)?;
            let handle = st.next_handle.fetch_add(1, Ordering::SeqCst) + 1;
            // cfg 随句柄保留（REQ-B/C/F REST 族要凭据；见 BlobPluginState.stores 注释）。
            st.stores.lock().unwrap().insert(handle, (store, cfg));
            let _ = &name; // 注册名透传（url 裁决保留签名）；s3 presign 对所有名字可用
            Ok(format!(r#"{{"handle":{handle}}}"#).into_bytes())
        })
    })
}

extern "C" fn put(handle: u64, key: RString, bytes: RBytes, _content_type: RString) -> FfiFuture {
    oj_plugin_ffi::catch_future(|| {
        let mut b = Vec::with_capacity(bytes.len());
        for x in &bytes {
            b.push(*x);
        }
        let st = state();
        oj_plugin_ffi::spawn_ffi_future(
            &st.rt,
            async move { st.do_put(handle, &key[..], &b).await },
        )
    })
}

extern "C" fn get(handle: u64, key: RString) -> FfiFuture {
    oj_plugin_ffi::catch_future(|| {
        let st = state();
        oj_plugin_ffi::spawn_ffi_future(&st.rt, async move { st.do_get(handle, &key[..]).await })
    })
}

extern "C" fn del(handle: u64, key: RString) -> FfiFuture {
    oj_plugin_ffi::catch_future(|| {
        let st = state();
        oj_plugin_ffi::spawn_ffi_future(&st.rt, async move { st.do_del(handle, &key[..]).await })
    })
}

extern "C" fn url(handle: u64, key: RString) -> FfiFuture {
    oj_plugin_ffi::catch_future(|| {
        let st = state();
        oj_plugin_ffi::spawn_ffi_future(&st.rt, async move { st.do_url(handle, &key[..]).await })
    })
}

/// ABI 9 上传直传预签名（put / multipart 四态，op JSON 语义见 oj-plugin-ffi blob.rs）。
extern "C" fn upload_url(handle: u64, key: RString, op: RString) -> FfiFuture {
    oj_plugin_ffi::catch_future(|| {
        let st = state();
        oj_plugin_ffi::spawn_ffi_future(&st.rt, async move {
            st.do_upload_url(handle, &key[..], &op[..]).await
        })
    })
}

/// content_type：S3 侧对象自身元数据负责 → 恒 None（空串）。key 校验语义与 core 对齐。
extern "C" fn content_type(_handle: u64, key: RString) -> FfiFuture {
    oj_plugin_ffi::catch_future(|| {
        oj_plugin_ffi::spawn_ffi_future(&state().rt, async move {
            os_path(&key[..])?;
            Ok(b"".to_vec())
        })
    })
}

// ---- ABI 10：流式上传（open/chunk/finish/abort）----

extern "C" fn put_stream_open(handle: u64, key: RString, _content_type: RString) -> FfiFuture {
    oj_plugin_ffi::catch_future(|| {
        let st = state();
        oj_plugin_ffi::spawn_ffi_future(&st.rt, async move {
            st.do_put_stream_open(handle, &key[..]).await
        })
    })
}

extern "C" fn put_stream_chunk(handle: u64, upload_id: u64, bytes: RBytes) -> FfiFuture {
    oj_plugin_ffi::catch_future(|| {
        let mut b = Vec::with_capacity(bytes.len());
        for x in &bytes {
            b.push(*x);
        }
        let st = state();
        oj_plugin_ffi::spawn_ffi_future(&st.rt, async move {
            st.do_put_stream_chunk(handle, upload_id, &b).await
        })
    })
}

extern "C" fn put_stream_finish(handle: u64, upload_id: u64) -> FfiFuture {
    oj_plugin_ffi::catch_future(|| {
        let st = state();
        oj_plugin_ffi::spawn_ffi_future(&st.rt, async move {
            st.do_put_stream_finish(handle, upload_id).await
        })
    })
}

extern "C" fn put_stream_abort(handle: u64, upload_id: u64) -> FfiFuture {
    oj_plugin_ffi::catch_future(|| {
        let st = state();
        oj_plugin_ffi::spawn_ffi_future(&st.rt, async move {
            st.do_put_stream_abort(handle, upload_id).await
        })
    })
}

// ---- ABI 11：服务端搬运 + 区间读 ----

extern "C" fn copy(handle: u64, src: RString, dst: RString) -> FfiFuture {
    oj_plugin_ffi::catch_future(|| {
        let st = state();
        oj_plugin_ffi::spawn_ffi_future(&st.rt, async move {
            st.do_copy(handle, &src[..], &dst[..]).await
        })
    })
}

extern "C" fn move_to(handle: u64, src: RString, dst: RString) -> FfiFuture {
    oj_plugin_ffi::catch_future(|| {
        let st = state();
        oj_plugin_ffi::spawn_ffi_future(&st.rt, async move {
            st.do_move(handle, &src[..], &dst[..]).await
        })
    })
}

extern "C" fn read_range(handle: u64, key: RString, offset: u64, len: u64) -> FfiFuture {
    oj_plugin_ffi::catch_future(|| {
        let st = state();
        oj_plugin_ffi::spawn_ffi_future(&st.rt, async move {
            st.do_read_range(handle, &key[..], offset, len).await
        })
    })
}

extern "C" fn close(handle: u64) {
    oj_plugin_ffi::catch_void(|| {
        state().stores.lock().unwrap().remove(&handle);
    })
}

static VTABLE: BlobBackendVtable = BlobBackendVtable {
    connect,
    put,
    get,
    del,
    url,
    upload_url,
    content_type,
    close,
    put_stream_open,
    put_stream_chunk,
    put_stream_finish,
    put_stream_abort,
    copy,
    move_to,
    read_range,
    list,
    buckets,
    bucket_info,
    metadata,
    versions,
    url_ex,
};

// ---- ABI 14（REQ-B/C/E）：对象存储能力面（签名 REST，实现见 rest.rs + impl BlobPluginState）----

extern "C" fn list(handle: u64, op: RString) -> FfiFuture {
    oj_plugin_ffi::catch_future(|| {
        let st = state();
        oj_plugin_ffi::spawn_ffi_future(&st.rt, async move { st.do_list(handle, &op[..]).await })
    })
}

extern "C" fn buckets(handle: u64, op: RString) -> FfiFuture {
    oj_plugin_ffi::catch_future(|| {
        let st = state();
        oj_plugin_ffi::spawn_ffi_future(&st.rt, async move { st.do_buckets(handle, &op[..]).await })
    })
}

extern "C" fn bucket_info(handle: u64, op: RString) -> FfiFuture {
    oj_plugin_ffi::catch_future(|| {
        let st = state();
        oj_plugin_ffi::spawn_ffi_future(
            &st.rt,
            async move { st.do_bucket_info(handle, &op[..]).await },
        )
    })
}

extern "C" fn metadata(handle: u64, key: RString, op: RString) -> FfiFuture {
    oj_plugin_ffi::catch_future(|| {
        let st = state();
        oj_plugin_ffi::spawn_ffi_future(&st.rt, async move {
            st.do_metadata(handle, &key[..], &op[..]).await
        })
    })
}

extern "C" fn versions(handle: u64, key: RString, op: RString) -> FfiFuture {
    oj_plugin_ffi::catch_future(|| {
        let st = state();
        oj_plugin_ffi::spawn_ffi_future(&st.rt, async move {
            st.do_versions(handle, &key[..], &op[..]).await
        })
    })
}

extern "C" fn url_ex(handle: u64, key: RString, op: RString) -> FfiFuture {
    oj_plugin_ffi::catch_future(|| {
        let st = state();
        oj_plugin_ffi::spawn_ffi_future(&st.rt, async move {
            st.do_url_ex(handle, &key[..], &op[..]).await
        })
    })
}

// ---- 入口 ----

fn descriptor() -> PluginDescriptor {
    PluginDescriptor {
        name: RString::from("blob-s3"),
        semver: RString::from(env!("CARGO_PKG_VERSION")),
        abi_version: ABI_VERSION,
        fingerprint: RString::from(oj_plugin_ffi::HOST_FINGERPRINT),
        desc: RString::from(
            "blob 轴 s3 cdylib 插件：object_store AmazonS3 迁自 core S3Blob（Task 4.2）",
        ),
    }
}

fn init(host: RArc<HostContext>, cfg: RString) -> RResult<PluginDescriptor, RString> {
    if PLUGIN.get().is_some() {
        return RResult::Ok(descriptor());
    }
    let _ = (&host, &cfg); // blob 插件 init 无装配期配置（每后端 cfg 在 connect 传入）
    // get_or_init：并发 init 时闭包只跑一次（竞争方阻塞复用），不重复建 runtime，
    // 避免 `let _ = set(st)` 在竞争下把败者的 tokio Runtime 从 async 上下文 drop 崩溃。
    PLUGIN.get_or_init(|| BlobPluginState {
        rt: runtime(),
        stores: Mutex::new(HashMap::new()),
        uploads: Mutex::new(HashMap::new()),
        next_handle: AtomicU64::new(0),
        next_upload: AtomicU64::new(0),
    });
    RResult::Ok(descriptor())
}

fn runtime() -> tokio::runtime::Runtime {
    // worker 只跑 IO 转发（object_store 自管连接），2 足够；缺省 = num_cpus 全核白占线程。
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("oj-blob-s3 tokio runtime")
}

oj_plugin_ffi::oj_plugin_entry!(init, blob => &VTABLE);

#[cfg(test)]
#[path = "lib_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "real_s3_capability_tests.rs"]
mod real_s3_capability;

#[cfg(test)]
#[path = "real_s3_versions_tests.rs"]
mod real_s3_versions;
