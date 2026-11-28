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
use object_store::signer::Signer;
use object_store::{ObjectStore, PutPayload};
use oj_plugin_ffi::{
    ABI_VERSION, BlobBackendVtable, FfiFuture, HostContext, PluginDescriptor, RArc, RBytes,
    RResult, RString,
};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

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

impl BlobPluginState {
    fn store(&self, handle: u64) -> Result<Arc<AmazonS3>, String> {
        self.stores
            .lock()
            .unwrap()
            .get(&handle)
            .map(|(s, _)| s.clone())
            .ok_or_else(|| format!("blob: unknown handle {handle}"))
    }

    fn cfg_of(&self, handle: u64) -> Result<S3Cfg, String> {
        self.stores
            .lock()
            .unwrap()
            .get(&handle)
            .map(|(_, c)| c.clone())
            .ok_or_else(|| format!("blob: unknown handle {handle}"))
    }

    async fn do_put(&self, handle: u64, key: &str, bytes: &[u8]) -> Result<Vec<u8>, String> {
        let path = os_path(key)?;
        self.store(handle)?
            .put(&path, PutPayload::from(bytes.to_vec()))
            .await
            .map_err(|e| blob_err("put", e))?;
        Ok(b"".to_vec())
    }

    async fn do_get(&self, handle: u64, key: &str) -> Result<Vec<u8>, String> {
        let path = os_path(key)?;
        let r = self
            .store(handle)?
            .get(&path)
            .await
            .map_err(|e| blob_err("get", e))?;
        Ok(r.bytes().await.map_err(|e| blob_err("get", e))?.to_vec())
    }

    async fn do_del(&self, handle: u64, key: &str) -> Result<Vec<u8>, String> {
        let path = os_path(key)?;
        match self.store(handle)?.delete(&path).await {
            Ok(()) => {}
            Err(object_store::Error::NotFound { .. }) => {}
            Err(e) => return Err(format!("blob del: {e}")),
        }
        Ok(b"".to_vec())
    }

    async fn do_url(&self, handle: u64, key: &str) -> Result<Vec<u8>, String> {
        let path = os_path(key)?;
        let u = self
            .store(handle)?
            .signed_url(Method::GET, &path, std::time::Duration::from_secs(15 * 60))
            .await
            .map_err(|e| blob_err("sign", e))?
            .to_string();
        Ok(u.into_bytes())
    }

    /// ABI 9 上传直传预签名 + REQ-F v0.1.147 multipart 五态（op JSON 契约见
    /// oj-plugin-ffi/src/blob.rs——本版起 multipart 全实装：initiate/list_parts/
    /// part（预签名）/complete/abort。initiate 与 complete/abort/list_parts 由插件
    /// 服务器侧执行（rest::call query auth）；part 预签名给客户端直传，partNumber/
    /// uploadId 参与签名）。
    async fn do_upload_url(&self, handle: u64, key: &str, op: &str) -> Result<Vec<u8>, String> {
        let path = os_path(key)?;
        let v: serde_json::Value =
            serde_json::from_str(op).map_err(|e| format!("blob s3 upload_url op: {e}"))?;
        let kind = v["kind"].as_str().unwrap_or("");
        let cfg = self.cfg_of(handle)?;
        let client = rest::shared_client();
        let resp = |val: serde_json::Value| Ok(val.to_string().into_bytes());
        match kind {
            "put" => {
                let u = self
                    .store(handle)?
                    .signed_url(Method::PUT, &path, std::time::Duration::from_secs(15 * 60))
                    .await
                    .map_err(|e| blob_err("sign", e))?
                    .to_string();
                Ok(upload_url_envelope(&u))
            }
            "multipart_initiate" => {
                let _ = path;
                let (status, body) = rest::call(
                    &cfg,
                    client,
                    "POST",
                    key,
                    &[("uploads".into(), "".into())],
                    None,
                )
                .await?;
                if status != 200 {
                    return Err(rest::classify_rest("multipart_initiate", status, &body));
                }
                let text = String::from_utf8_lossy(&body);
                let upload_id = rest::xml_tag(&text, "UploadId").ok_or_else(|| {
                    "blob s3 multipart_initiate: no UploadId in response".to_string()
                })?;
                resp(serde_json::json!({ "uploadId": upload_id }))
            }
            "multipart_part" => {
                let upload_id = v["upload_id"].as_str().unwrap_or_default();
                let part_number = v["part_number"].as_u64().unwrap_or(0);
                if upload_id.is_empty() || !(1..=10000).contains(&part_number) {
                    return Err(
                        "blob:param: multipart_part needs upload_id and part_number (1..=10000)"
                            .into(),
                    );
                }
                let u = rest::presign(
                    &cfg,
                    "PUT",
                    key,
                    &[
                        ("partNumber".to_string(), part_number.to_string()),
                        ("uploadId".to_string(), upload_id.to_string()),
                    ],
                    15 * 60,
                )?;
                resp(serde_json::json!({ "url": u }))
            }
            "multipart_list_parts" => {
                let upload_id = v["upload_id"].as_str().unwrap_or_default();
                if upload_id.is_empty() {
                    return Err("blob:param: multipart_list_parts needs upload_id".into());
                }
                let (status, body) = rest::call(
                    &cfg,
                    client,
                    "GET",
                    key,
                    &[("uploadId".to_string(), upload_id.to_string())],
                    None,
                )
                .await?;
                if status != 200 {
                    return Err(rest::classify_rest("multipart_list_parts", status, &body));
                }
                let text = String::from_utf8_lossy(&body);
                let rows: Vec<serde_json::Value> =
                    rest::xml_entries(&text, "Part", &["PartNumber", "Size", "ETag"])
                        .into_iter()
                        .filter_map(|r| {
                            let pn = r[0].as_ref()?.parse::<u64>().ok()?;
                            let size = r[1].as_ref()?.parse::<u64>().ok()?;
                            let etag = r[2].clone()?.trim_matches('"').to_string();
                            Some(serde_json::json!({"partNumber": pn, "size": size, "etag": etag}))
                        })
                        .collect();
                resp(serde_json::json!({ "parts": rows }))
            }
            "multipart_complete" => {
                let upload_id = v["upload_id"].as_str().unwrap_or_default().to_string();
                let parts = v["parts"].as_array().cloned().unwrap_or_default();
                if upload_id.is_empty() || parts.is_empty() {
                    return Err("blob:param: multipart_complete needs upload_id and parts".into());
                }
                // 按 partNumber 排序后提交（REQ §3.2）；重复/缺失 partNumber 报参数错。
                let mut rows: Vec<(u64, String)> = parts
                    .iter()
                    .map(|p| {
                        (
                            p["part_number"].as_u64().unwrap_or(0),
                            p["etag"]
                                .as_str()
                                .unwrap_or_default()
                                .trim_matches('"')
                                .to_string(),
                        )
                    })
                    .collect();
                rows.sort_by_key(|(pn, _)| *pn);
                if rows
                    .iter()
                    .any(|(pn, _)| *pn == 0 || !(1..=10000).contains(pn))
                {
                    return Err("blob:param: multipart_complete part_number out of range".into());
                }
                if rows.windows(2).any(|w| w[0].0 == w[1].0) {
                    return Err("blob:param: multipart_complete duplicate part_number".into());
                }
                let xml = format!(
                    "<CompleteMultipartUpload>{}</CompleteMultipartUpload>",
                    rows.iter()
                        .map(|(pn, etag)| format!(
                            "<Part><PartNumber>{pn}</PartNumber><ETag>{etag}</ETag></Part>"
                        ))
                        .collect::<String>()
                );
                let (status, body) = rest::call(
                    &cfg,
                    client,
                    "POST",
                    key,
                    &[("uploadId".to_string(), upload_id)],
                    Some(xml.as_bytes()),
                )
                .await?;
                // S3 文档化形态：HTTP 200 + body 为 <Error>（InternalError，退避重试）——
                // complete 的 200 也必须扫 body（工程评审缺陷 2）。
                if status != 200 {
                    return Err(rest::classify_rest("multipart_complete", status, &body));
                }
                let text = String::from_utf8_lossy(&body);
                if rest::xml_error_code(&text).is_some() || rest::xml_tag(&text, "ETag").is_none() {
                    return Err(format!(
                        "blob:throttled: multipart_complete returned error body (retry with backoff): {}",
                        crate::scrub(text.trim())
                    ));
                }
                resp(serde_json::json!({}))
            }
            "multipart_abort" => {
                let upload_id = v["upload_id"].as_str().unwrap_or_default().to_string();
                if upload_id.is_empty() {
                    return Err("blob:param: multipart_abort needs upload_id".into());
                }
                let (status, body) = rest::call(
                    &cfg,
                    client,
                    "DELETE",
                    key,
                    &[("uploadId".to_string(), upload_id)],
                    None,
                )
                .await?;
                // 幂等口径 =「该 uploadId 下不存在未完成分片」：已取消/已完成（404
                // NoSuchUpload）都视为成功；误判消除（分布式评审 §3.3.7——abort 成功
                // ≠ 对象未产生，终态以 metadata 为准，宿主文档化）。
                if status == 404 {
                    return resp(serde_json::json!({}));
                }
                if status != 200 && status != 204 {
                    return Err(rest::classify_rest("multipart_abort", status, &body));
                }
                resp(serde_json::json!({}))
            }
            other => Err(format!(
                "blob:not_supported: upload_url kind '{other}' not supported"
            )),
        }
    }

    // ---- ABI 10：流式上传（multipart：每满 8 MiB 一个 part；finish 收尾 part + complete；
    // abort 取消 multipart——S3 不清理已传 part，不 abort 会 orphan parts 烧钱）----

    async fn do_put_stream_open(&self, handle: u64, key: &str) -> Result<Vec<u8>, String> {
        let path = os_path(key)?;
        let store = self.store(handle)?;
        let upload = store
            .put_multipart(&path)
            .await
            .map_err(|e| blob_err("put_stream_open", e))?;
        let id = self.next_upload.fetch_add(1, Ordering::SeqCst) + 1;
        self.uploads.lock().unwrap().insert(
            id,
            Arc::new(tokio::sync::Mutex::new(PutStream {
                upload,
                buf: Vec::new(),
            })),
        );
        Ok(format!(r#"{{"upload_id":{id}}}"#).into_bytes())
    }

    async fn do_put_stream_chunk(
        &self,
        handle: u64,
        upload_id: u64,
        bytes: &[u8],
    ) -> Result<Vec<u8>, String> {
        let s = {
            let m = self.uploads.lock().unwrap();
            m.get(&upload_id)
                .cloned()
                .ok_or_else(|| format!("blob put_stream_chunk: unknown upload {upload_id}"))?
        };
        let mut g = s.lock().await;
        g.buf.extend_from_slice(bytes);
        // 定长出块：凑满 8 MiB 即推一个 part（剩余尾量留给后续 chunk / finish）。
        while g.buf.len() >= PART_SIZE {
            let chunk: Vec<u8> = g.buf.drain(..PART_SIZE).collect();
            g.upload
                .put_part(chunk.into())
                .await
                .map_err(|e| blob_err("put_stream_chunk", e))?;
        }
        let _ = handle;
        Ok(b"".to_vec())
    }

    async fn do_put_stream_finish(&self, handle: u64, upload_id: u64) -> Result<Vec<u8>, String> {
        let s = {
            let mut m = self.uploads.lock().unwrap();
            m.remove(&upload_id)
                .ok_or_else(|| format!("blob put_stream_finish: unknown upload {upload_id}"))?
        };
        let mut g = s.lock().await;
        // 尾块（< 8 MiB）作为最后 part 推出，再 complete 使对象原子可见。
        if !g.buf.is_empty() {
            let rest = std::mem::take(&mut g.buf);
            g.upload
                .put_part(rest.into())
                .await
                .map_err(|e| blob_err("put_stream_finish", e))?;
        }
        g.upload
            .complete()
            .await
            .map_err(|e| blob_err("put_stream_finish", e))?;
        let _ = handle;
        Ok(b"".to_vec())
    }

    // ---- ABI 11：服务端搬运 + 区间读（字节均不过 V8）----

    /// 服务端复制（CopyObject）：**src 保留**。`src == dst` 为 no-op。
    async fn do_copy(&self, handle: u64, src: &str, dst: &str) -> Result<Vec<u8>, String> {
        if src == dst {
            return Ok(b"".to_vec());
        }
        let from = os_path(src)?;
        let to = os_path(dst)?;
        self.store(handle)?
            .copy(&from, &to)
            .await
            .map_err(|e| blob_err("copy", e))?;
        Ok(b"".to_vec())
    }

    /// 服务端搬移（object_store rename = copy + delete）：**src 不再存在**。
    async fn do_move(&self, handle: u64, src: &str, dst: &str) -> Result<Vec<u8>, String> {
        if src == dst {
            return Ok(b"".to_vec());
        }
        let from = os_path(src)?;
        let to = os_path(dst)?;
        self.store(handle)?
            .rename(&from, &to)
            .await
            .map_err(|e| blob_err("move", e))?;
        Ok(b"".to_vec())
    }

    /// 区间读：先 head 取 size 再 `get_range`——S3 对越界区间返回 416，故在插件侧先截断
    ///（契约要求短读截断，不能把 416 抛给 JS）。offset 过尾 → 空字节。
    async fn do_read_range(
        &self,
        handle: u64,
        key: &str,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, String> {
        let path = os_path(key)?;
        let store = self.store(handle)?;
        let size = store
            .head(&path)
            .await
            .map_err(|e| blob_err("readRange", e))?
            .size as u64;
        let start = offset.min(size) as usize;
        let end = offset.saturating_add(len).min(size) as usize;
        if end <= start {
            return Ok(b"".to_vec());
        }
        Ok(store
            .get_range(&path, start..end)
            .await
            .map_err(|e| blob_err("readRange", e))?
            .to_vec())
    }

    async fn do_put_stream_abort(&self, handle: u64, upload_id: u64) -> Result<Vec<u8>, String> {
        let s = {
            let mut m = self.uploads.lock().unwrap();
            m.remove(&upload_id)
                .ok_or_else(|| format!("blob put_stream_abort: unknown upload {upload_id}"))?
        };
        let mut g = s.lock().await;
        g.upload
            .abort()
            .await
            .map_err(|e| blob_err("put_stream_abort", e))?;
        let _ = handle;
        Ok(b"".to_vec())
    }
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

impl BlobPluginState {
    /// REQ-B 对象枚举。list-type=2 原生分页（continuation-token 透传为不透明 token 的
    /// 内载荷）；includeVersions → GET ?versions（key-marker+version-id-marker 双标记
    /// 以 JSON 串打包进同一 token 槽）。
    async fn do_list(&self, handle: u64, op: &str) -> Result<Vec<u8>, String> {
        let v: serde_json::Value =
            serde_json::from_str(op).map_err(|e| format!("blob:param: list op: {e}"))?;
        let prefix = v["prefix"].as_str().unwrap_or("").to_string();
        let delimiter = v["delimiter"].as_str().unwrap_or("").to_string();
        let max_keys = v["maxKeys"].as_u64().unwrap_or(1000).clamp(1, 1000);
        let include_versions = v["includeVersions"].as_bool().unwrap_or(false);
        let cfg = self.cfg_of(handle)?;
        let client = rest::shared_client();
        if include_versions {
            // 版本视图：key-marker + version-id-marker 双标记打包为 JSON 串。
            let cur = v["cursor"].clone();
            if !cur.is_null() && cur["s3"].as_str().is_none() {
                // 与下方当前视图同口径：local 形游标贴给 s3 = 跨后端参数错误，
                // 不静默当「无 cursor」从头列（token 驱动客户端会死循环翻页）。
                return Err("blob:param: continuationToken does not belong to this backend".into());
            }
            let cur = cur["s3"].as_str().unwrap_or("");
            let (key_marker, vid_marker): (Option<String>, Option<String>) = if cur.is_empty() {
                (None, None)
            } else {
                let c: serde_json::Value = serde_json::from_str(cur).map_err(|_| {
                    "blob:param: continuationToken does not belong to this backend".to_string()
                })?;
                (
                    c["key"].as_str().map(str::to_string),
                    c["vid"].as_str().map(str::to_string),
                )
            };
            let mut q: Vec<(String, String)> = vec![
                ("versions".into(), "".into()),
                ("prefix".into(), prefix),
                ("max-keys".into(), max_keys.to_string()),
            ];
            if let Some(k) = key_marker {
                q.push(("key-marker".into(), k));
            }
            if let Some(vid) = vid_marker {
                q.push(("version-id-marker".into(), vid));
            }
            let (status, body) = rest::call(&cfg, client, "GET", "", &q, None).await?;
            if status != 200 {
                return Err(rest::classify_rest("list(versions)", status, &body));
            }
            let text = String::from_utf8_lossy(&body);
            let mut rows: Vec<(u64, serde_json::Value)> = Vec::new();
            for r in rest::xml_entries(
                &text,
                "Version",
                &[
                    "Key",
                    "VersionId",
                    "IsLatest",
                    "LastModified",
                    "Size",
                    "ETag",
                    "StorageClass",
                ],
            ) {
                let key = r[0].clone().unwrap_or_default();
                let lm = rest::iso8601_to_ms(&r[3].clone().unwrap_or_default());
                rows.push((
                    lm,
                    serde_json::json!({
                        "key": key,
                        "versionId": r[1].clone().unwrap_or_default(),
                        "isLatest": r[2].as_deref() == Some("true"),
                        "lastModifiedMs": lm,
                        "size": r[4].as_ref().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0),
                        "etag": r[5].as_ref().map(|e| e.trim_matches('"').to_string()),
                        "storageClass": r[6].clone(),
                    }),
                ));
            }
            for r in rest::xml_entries(
                &text,
                "DeleteMarker",
                &["Key", "VersionId", "IsLatest", "LastModified"],
            ) {
                let key = r[0].clone().unwrap_or_default();
                let lm = rest::iso8601_to_ms(&r[3].clone().unwrap_or_default());
                rows.push((
                    lm,
                    serde_json::json!({
                        "key": key,
                        "versionId": r[1].clone().unwrap_or_default(),
                        "isLatest": r[2].as_deref() == Some("true"),
                        "lastModifiedMs": lm,
                        "size": 0,
                        "isDeleteMarker": true,
                    }),
                ));
            }
            // lastModifiedMs 倒序（REQ-C §3.2 版本口径）。
            rows.sort_by_key(|r| std::cmp::Reverse(r.0));
            let objects: Vec<serde_json::Value> = rows.into_iter().map(|(_, v)| v).collect();
            let truncated = rest::xml_tag(&text, "IsTruncated").as_deref() == Some("true");
            let next = if truncated {
                let next_key = rest::xml_tag(&text, "NextKeyMarker");
                let next_vid = rest::xml_tag(&text, "NextVersionIdMarker");
                let packed = serde_json::json!({"key": next_key, "vid": next_vid}).to_string();
                Some(serde_json::json!({"s3": packed}))
            } else {
                None
            };
            return Ok(serde_json::json!({
                "objects": objects, "prefixes": [], "isTruncated": truncated, "next": next,
            })
            .to_string()
            .into_bytes());
        }
        // 当前视图（ListObjectsV2）。
        let mut q: Vec<(String, String)> = vec![
            ("list-type".into(), "2".into()),
            ("prefix".into(), prefix),
            ("max-keys".into(), max_keys.to_string()),
        ];
        if !delimiter.is_empty() {
            q.push(("delimiter".into(), delimiter));
        }
        let cur = v["cursor"].clone();
        if let Some(s3tok) = cur["s3"].as_str() {
            if !s3tok.is_empty() {
                q.push(("continuation-token".into(), s3tok.to_string()));
            }
        } else if !cur.is_null() {
            // local 形游标贴给 s3 后端 = 跨后端 token（op 层身份已过，形状不匹配兜底）。
            return Err("blob:param: continuationToken does not belong to this backend".into());
        }
        let (status, body) = rest::call(&cfg, client, "GET", "", &q, None).await?;
        if status != 200 {
            return Err(rest::classify_rest("list", status, &body));
        }
        let text = String::from_utf8_lossy(&body);
        let objects: Vec<serde_json::Value> = rest::xml_entries(
            &text,
            "Contents",
            &["Key", "Size", "LastModified", "ETag", "StorageClass"],
        )
        .into_iter()
        .map(|r| {
            let mut o = serde_json::json!({
                "key": r[0].clone().unwrap_or_default(),
                "size": r[1].as_ref().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0),
                "lastModifiedMs": rest::iso8601_to_ms(&r[2].clone().unwrap_or_default()),
            });
            if let Some(e) = r[3].as_ref() {
                o["etag"] = serde_json::Value::String(e.trim_matches('"').to_string());
            }
            if let Some(sc) = r[4].as_ref().filter(|s| !s.is_empty()) {
                o["storageClass"] = serde_json::Value::String(sc.clone());
            }
            o
        })
        .collect();
        let prefixes: Vec<String> = rest::xml_entries(&text, "CommonPrefixes", &["Prefix"])
            .into_iter()
            .filter_map(|r| r[0].clone())
            .collect();
        let truncated = rest::xml_tag(&text, "IsTruncated").as_deref() == Some("true");
        let next = if truncated {
            rest::xml_tag(&text, "NextContinuationToken").map(|t| serde_json::json!({"s3": t}))
        } else {
            None
        };
        Ok(serde_json::json!({
            "objects": objects, "prefixes": prefixes, "isTruncated": truncated, "next": next,
        })
        .to_string()
        .into_bytes())
    }

    /// REQ-C 桶枚举（GET Service；canonical uri = "/"，presign_service 专门签）。
    async fn do_buckets(&self, handle: u64, _op: &str) -> Result<Vec<u8>, String> {
        let cfg = self.cfg_of(handle)?;
        let client = rest::shared_client();
        let (status, body) = rest::call_service(&cfg, client).await?;
        if status != 200 {
            return Err(rest::classify_rest("buckets", status, &body));
        }
        let text = String::from_utf8_lossy(&body);
        let rows: Vec<serde_json::Value> =
            rest::xml_entries(&text, "Bucket", &["Name", "CreationDate"])
                .into_iter()
                .map(|r| {
                    let mut o = serde_json::json!({"name": r[0].clone().unwrap_or_default()});
                    if let Some(d) = r[1].as_ref() {
                        let ms = rest::iso8601_to_ms(d);
                        if ms > 0 {
                            o["createdAtMs"] = serde_json::Value::Number(ms.into());
                        }
                    }
                    o
                })
                .collect();
        Ok(serde_json::json!({"buckets": rows})
            .to_string()
            .into_bytes())
    }

    /// REQ-C 桶信息：三探测（versioning/encryption/lifecycle），单项失败进 errors
    /// 不炸整调用（尽力而为契约）。
    async fn do_bucket_info(&self, handle: u64, op: &str) -> Result<Vec<u8>, String> {
        let v: serde_json::Value =
            serde_json::from_str(op).map_err(|e| format!("blob:param: bucketInfo op: {e}"))?;
        let bucket = v["bucket"].as_str().unwrap_or("").to_string();
        if bucket.is_empty() {
            return Err("blob:param: bucketInfo needs bucket".into());
        }
        let cfg = self.cfg_of(handle)?;
        // 桶名可非默认桶（bucketInfo(bucket) 语义）：临时切桶视图。
        let mut bcfg = cfg.clone();
        bcfg.bucket = Some(bucket);
        let client = rest::shared_client();
        let mut errors: Vec<serde_json::Value> = Vec::new();
        let mut versioning = "Unknown".to_string();
        let mut encryption: Option<String> = None;
        let mut lifecycle: Vec<serde_json::Value> = Vec::new();

        let (status, body) = rest::call(
            &bcfg,
            client,
            "GET",
            "",
            &[("versioning".into(), "".into())],
            None,
        )
        .await?;
        if status == 200 {
            match rest::xml_tag(&String::from_utf8_lossy(&body), "Status").as_deref() {
                Some("Enabled") => versioning = "Enabled".into(),
                Some("Suspended") => versioning = "Suspended".into(),
                _ => versioning = "Disabled".into(), // 空配置 = 未开版本
            }
        } else {
            errors.push(serde_json::json!({"field": "versioning", "code": "access_denied", "message": crate::scrub(&rest::classify_rest("versioning", status, &body))}));
        }

        let (status, body) = rest::call(
            &bcfg,
            client,
            "GET",
            "",
            &[("encryption".into(), "".into())],
            None,
        )
        .await?;
        if status == 200 {
            let text = String::from_utf8_lossy(&body);
            encryption = rest::xml_tag(&text, "SSEAlgorithm")
                .or_else(|| rest::xml_tag(&text, "KMSMasterKeyID"));
        } else if status == 404 {
            // 未配置默认加密 = 正常态（不进 errors，字段缺席）。
        } else {
            errors.push(serde_json::json!({"field": "encryption", "code": "access_denied", "message": crate::scrub(&rest::classify_rest("encryption", status, &body))}));
        }

        let (status, body) = rest::call(
            &bcfg,
            client,
            "GET",
            "",
            &[("lifecycle".into(), "".into())],
            None,
        )
        .await?;
        if status == 200 {
            let text = String::from_utf8_lossy(&body);
            for r in rest::xml_entries(&text, "Rule", &["ID", "Status", "Days"]) {
                let id = r[0].clone().unwrap_or_default();
                let rule_status = r[1].clone().unwrap_or_default();
                let mut rule = serde_json::json!({"id": id, "status": rule_status});
                if let Some(days) = r[2].as_ref().and_then(|d| d.parse::<u64>().ok()) {
                    rule["expirationDays"] = serde_json::Value::Number(days.into());
                }
                lifecycle.push(rule);
            }
            if !lifecycle.is_empty() {
                // 有规则才返回；空配置 = 字段缺席。
            }
        } else if status != 404 {
            errors.push(serde_json::json!({"field": "lifecycleRules", "code": "access_denied", "message": crate::scrub(&rest::classify_rest("lifecycle", status, &body))}));
        }

        let mut out = serde_json::json!({"versioning": versioning});
        if let Some(e) = encryption {
            out["encryption"] = serde_json::Value::String(e);
        }
        if !lifecycle.is_empty() {
            out["lifecycleRules"] = serde_json::Value::Array(lifecycle);
        }
        if !errors.is_empty() {
            out["errors"] = serde_json::Value::Array(errors);
        }
        Ok(out.to_string().into_bytes())
    }

    /// REQ-C 对象元数据：REST HEAD（x-amz-meta-* 全量回显，键保留原样）。
    async fn do_metadata(&self, handle: u64, key: &str, _op: &str) -> Result<Vec<u8>, String> {
        let path = os_path(key)?;
        let _ = path;
        let cfg = self.cfg_of(handle)?;
        let client = rest::shared_client();
        let url = rest::presign(&cfg, "HEAD", key, &[], 60)?;
        let resp = client
            .head(&url)
            .send()
            .await
            .map_err(|e| format!("blob:net: metadata: {}", crate::scrub(&e.to_string())))?;
        let status = resp.status().as_u16();
        if status == 404 {
            return Err(format!("blob:notfound: metadata: object '{key}' not found"));
        }
        if status != 200 {
            return Err(format!("blob:net: metadata: status {status}"));
        }
        let mut user_meta = serde_json::Map::new();
        let mut ct = None;
        let mut size = 0u64;
        let mut etag = None;
        let mut last_modified_ms = 0u64;
        for (name, value) in resp.headers() {
            let lname = name.as_str().to_ascii_lowercase();
            let val = value.to_str().unwrap_or_default().to_string();
            match lname.as_str() {
                "content-type" => ct = Some(val),
                "content-length" => size = val.parse().unwrap_or(0),
                "etag" => etag = Some(val.trim_matches('"').to_string()),
                "last-modified" => last_modified_ms = parse_http_date_ms(&val),
                _ if lname.starts_with("x-amz-meta-") => {
                    user_meta.insert(
                        lname.trim_start_matches("x-amz-meta-").to_string(),
                        serde_json::Value::String(val),
                    );
                }
                _ => {}
            }
        }
        Ok(serde_json::json!({
            "contentType": ct, "size": size, "lastModifiedMs": last_modified_ms,
            "etag": etag, "userMetadata": user_meta,
        })
        .to_string()
        .into_bytes())
    }

    /// REQ-C 对象版本列表（GET ?versions&prefix=key；未开版本/不存在 = []——S3 天然语义）。
    async fn do_versions(&self, handle: u64, key: &str, _op: &str) -> Result<Vec<u8>, String> {
        let path = os_path(key)?;
        let _ = path;
        let cfg = self.cfg_of(handle)?;
        let client = rest::shared_client();
        let q = [
            ("versions".to_string(), "".to_string()),
            ("prefix".to_string(), key.to_string()),
        ];
        let (status, body) = rest::call(&cfg, client, "GET", "", &q, None).await?;
        if status != 200 {
            return Err(rest::classify_rest("versions", status, &body));
        }
        let text = String::from_utf8_lossy(&body);
        Ok(serde_json::json!({"versions": version_rows(&text, key)})
            .to_string()
            .into_bytes())
    }

    /// REQ-E 带参预签名：caps 探测（同槽 kind:"caps"）；带参 = AwsAuthorizer 语义经
    /// rest::presign（TTL 60..604800 已由宿主校验；response-content-disposition 参与签名）。
    async fn do_url_ex(&self, handle: u64, key: &str, op: &str) -> Result<Vec<u8>, String> {
        let v: serde_json::Value =
            serde_json::from_str(op).map_err(|e| format!("blob:param: url_ex op: {e}"))?;
        if v["kind"].as_str() == Some("caps") {
            // caps 探测的 key 是宿主占位空串——先答能力再验 key。
            return Ok(serde_json::json!({
                "maxTtlSeconds": 604800, "supportsDisposition": true, "returnsUnauthenticatedLink": false
            }).to_string().into_bytes());
        }
        os_path(key)?;
        let cfg = self.cfg_of(handle)?;
        let expires = v["expiresIn"].as_u64().unwrap_or(900).clamp(60, 604_800);
        let mut q: Vec<(String, String)> = Vec::new();
        if let Some(d) = v["disposition"].as_str().filter(|s| !s.is_empty()) {
            let fname = v["fileName"].as_str().unwrap_or_default();
            q.push((
                "response-content-disposition".into(),
                rest::content_disposition(d, fname),
            ));
        }
        let url = rest::presign(&cfg, "GET", key, &q, expires)?;
        Ok(serde_json::json!({"url": url}).to_string().into_bytes())
    }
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
mod tests {
    use super::*;

    /// cfg 校验离线路径：bucket/region 必填 fail-fast。
    #[test]
    fn build_store_requires_bucket_and_region() {
        let missing_bucket = S3Cfg {
            bucket: None,
            region: Some("us-east-1".into()),
            ..Default::default()
        };
        assert!(build_store(&missing_bucket).is_err());
        let missing_region = S3Cfg {
            bucket: Some("b".into()),
            region: None,
            ..Default::default()
        };
        assert!(build_store(&missing_region).is_err());
        // 仅 bucket+region 可离线构造（build 不触网）。
        let ok = S3Cfg {
            bucket: Some("my-bucket".into()),
            region: Some("us-east-1".into()),
            ..Default::default()
        };
        assert!(build_store(&ok).is_ok());
    }

    /// http 端点的离线回归闸：明文端点必须走到**网络**阶段（连不上 → 报错里含 connect/sending），
    /// 而不是「建请求」阶段被拒。后者 = object_store 默认 `allow_http=false` →
    /// reqwest `https_only(true)` → `builder error for url`，正是 MinIO 明文端点全废的那个
    /// 100% 断链（详见 plane/apps/api-oj/docs/poc-report.md §G④-a）。
    /// 不联网：打本机一个必然关闭的端口，只断言错误**类别**。
    #[tokio::test]
    async fn http_endpoint_reaches_network_not_url_builder() {
        let cfg = S3Cfg {
            driver: "s3".into(),
            endpoint: Some("http://127.0.0.1:1".into()),
            bucket: Some("b".into()),
            region: Some("us-east-1".into()),
            access_key: Some("k".into()),
            secret_key: Some("s".into()),
            path_style: true,
            ..Default::default()
        };
        let store = build_store(&cfg).expect("build");
        let err = store
            .put(&os_path("x.txt").unwrap(), PutPayload::from(b"x".to_vec()))
            .await
            .expect_err("closed port must fail")
            .to_string();
        assert!(
            !err.contains("builder error"),
            "http 端点被建请求阶段拒绝（allow_http 未放开）: {err}"
        );
    }

    #[test]
    fn valid_key_rejects_traversal_and_absolute() {
        for bad in ["../x", "a/../b", "", "/abs", "a//b", "a\\b"] {
            assert!(!valid_key(bad), "{bad}");
        }
        assert!(valid_key("a/b.png"));
    }

    /// versions 的 prefix 是前缀匹配：共享前缀的其他 key（"ab"、"a/old.txt"）必须
    /// 被 Key == key 精确过滤掉；DeleteMarker 同口径；输出 lastModifiedMs 倒序。
    #[test]
    fn version_rows_filters_exact_key() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListVersionsResult>
  <Version><Key>a</Key><VersionId>v1</VersionId><IsLatest>true</IsLatest><LastModified>2024-01-01T00:00:00.000Z</LastModified><Size>3</Size><ETag>"e1"</ETag></Version>
  <Version><Key>ab</Key><VersionId>v2</VersionId><IsLatest>true</IsLatest><LastModified>2024-01-02T00:00:00.000Z</LastModified><Size>4</Size><ETag>"e2"</ETag></Version>
  <DeleteMarker><Key>a/old.txt</Key><VersionId>v3</VersionId><IsLatest>true</IsLatest><LastModified>2024-01-03T00:00:00.000Z</LastModified></DeleteMarker>
  <DeleteMarker><Key>a</Key><VersionId>v0</VersionId><IsLatest>false</IsLatest><LastModified>2023-12-31T00:00:00.000Z</LastModified></DeleteMarker>
</ListVersionsResult>"#;
        let rows = version_rows(xml, "a");
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[0]["versionId"], "v1");
        assert_eq!(rows[1]["versionId"], "v0");
        assert_eq!(rows[1]["isDeleteMarker"], true);
        assert!(version_rows(xml, "missing").is_empty());
    }

    /// upload_url 信封必须是**合法 JSON**：URL 含非 ASCII（Rust `{:?}` 会产出 `\u{…}`
    /// 转义，非 JSON——宿主 JSON.parse 炸，即本信封改走 serde_json 的原因）。
    #[test]
    fn upload_url_envelope_is_valid_json_for_non_ascii_urls() {
        let u = "https://b.s3.amazonaws.com/oj/键.png?X-Amz-Signature=abc&x=%E9%94%AE";
        let v: serde_json::Value =
            serde_json::from_slice(&upload_url_envelope(u)).expect("must be valid JSON");
        assert_eq!(v["url"], u, "{v}");
    }

    /// 真实 s3 e2e（env-gated）：`OJ_TEST_S3 = endpoint|bucket|region|access|secret|path_style`
    /// 未设置 → 跳过（不进网络）。
    #[tokio::test(flavor = "multi_thread")]
    async fn real_s3_roundtrip_via_vtable() {
        let Ok(dsn) = std::env::var("OJ_TEST_S3") else {
            eprintln!("skip: OJ_TEST_S3 unset");
            return;
        };
        let p: Vec<&str> = dsn.split('|').collect();
        assert!(
            p.len() >= 5,
            "OJ_TEST_S3 = endpoint|bucket|region|access|secret|path_style"
        );
        let cfg = serde_json::json!({
            "driver": "s3",
            "root": "",
            "endpoint": p[0],
            "bucket": p[1],
            "region": p[2],
            "access_key": p[3],
            "secret_key": p[4],
            "path_style": p.get(5).map(|s| *s == "true").unwrap_or(true),
        })
        .to_string();
        let desc = match std::result::Result::from(init(host(), RString::from(cfg.as_str()))) {
            Ok(d) => d,
            Err(e) => panic!("init failed: {}", &e[..]),
        };
        assert_eq!(&desc.name[..], "blob-s3");

        let bytes = drive(&mut connect(
            RString::from("default"),
            RString::from(cfg.as_str()),
        ))
        .await
        .expect("connect");
        let handle = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["handle"]
            .as_u64()
            .unwrap();

        let key = format!("oj-test/{}.bin", std::process::id());
        drive(&mut put(
            handle,
            RString::from(key.as_str()),
            crate::tests::rbytes(b"hello-s3"),
            RString::from("application/octet-stream"),
        ))
        .await
        .expect("put");
        let got = drive(&mut get(handle, RString::from(key.as_str())))
            .await
            .expect("get");
        assert_eq!(got, b"hello-s3");
        let u = drive(&mut url(handle, RString::from(key.as_str())))
            .await
            .expect("url");
        assert!(
            String::from_utf8(u).unwrap().starts_with("http"),
            "presigned url"
        );
        drive(&mut del(handle, RString::from(key.as_str())))
            .await
            .expect("del");
        assert!(
            drive(&mut get(handle, RString::from(key.as_str())))
                .await
                .is_err()
        );

        close(handle);
    }

    pub(crate) extern "C" fn test_log(_level: u8, _msg: RString) {}
    pub(crate) extern "C" fn test_deliver(_topic: RString, _payload: RBytes) {}

    fn host() -> RArc<HostContext> {
        RArc::new(HostContext {
            log: crate::tests::test_log,
            deliver: crate::tests::test_deliver,
        })
    }

    pub(crate) fn rbytes(b: &[u8]) -> RBytes {
        let mut v = RBytes::new();
        for x in b {
            v.push(*x);
        }
        v
    }

    /// FfiFuture → 测试异步桥（等价 core await_ffi 的 poll 轮询）。
    async fn drive(fut: &mut FfiFuture) -> Result<Vec<u8>, String> {
        // 以真实墙钟时间为界轮询（同 oj-es 的 drive）：固定 10w 次 yield_now 在 CI
        // 负载/优化下会在插件 rt 的任务完成前耗尽预算，误报 "ffi drive timeout"。
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            match (fut.poll)(fut.state) {
                0 => {
                    if std::time::Instant::now() >= deadline {
                        (fut.free)(fut.state); // 超时也要释放 state（防 FfiTask 泄漏）
                        fut.state = std::ptr::null_mut();
                        return Err("ffi drive timeout".into());
                    }
                    tokio::time::sleep(std::time::Duration::from_micros(100)).await;
                }
                code => {
                    let r = (fut.take)(fut.state);
                    (fut.free)(fut.state);
                    fut.state = std::ptr::null_mut();
                    return match (code, std::result::Result::from(r)) {
                        (1, Ok(b)) => Ok(b.iter().copied().collect()),
                        (_, Err(e)) => Err(e[..].to_string()),
                        _ => Err("ffi drive timeout".into()),
                    };
                }
            }
        }
    }
}

// ---- REQ-B/C/E/F 真腿（env-gated；MinIO 前置见 docs/upstream-blob-capability-plan.md §5）----

#[cfg(test)]
mod real_s3_capability {
    use super::*;

    /// `OJ_TEST_S3 = endpoint|bucket|region|access|secret|path_style` 未设 → 诚实 skip。
    fn dsn() -> Option<S3Cfg> {
        let Ok(d) = std::env::var("OJ_TEST_S3") else {
            eprintln!("skip: OJ_TEST_S3 unset");
            return None;
        };
        let p: Vec<&str> = d.split('|').collect();
        if p.len() < 5 {
            eprintln!("skip: OJ_TEST_S3 malformed");
            return None;
        }
        Some(S3Cfg {
            endpoint: Some(p[0].into()),
            bucket: Some(p[1].into()),
            region: Some(p[2].into()),
            access_key: Some(p[3].into()),
            secret_key: Some(p[4].into()),
            path_style: p.get(5).map(|s| *s == "true").unwrap_or(true),
            ..Default::default()
        })
    }

    fn host() -> RArc<HostContext> {
        RArc::new(HostContext {
            log: crate::tests::test_log,
            deliver: crate::tests::test_deliver,
        })
    }

    async fn drive(fut: &mut FfiFuture) -> Result<Vec<u8>, String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            match (fut.poll)(fut.state) {
                0 => {
                    if std::time::Instant::now() >= deadline {
                        (fut.free)(fut.state);
                        fut.state = std::ptr::null_mut();
                        return Err("ffi drive timeout".into());
                    }
                    tokio::time::sleep(std::time::Duration::from_micros(100)).await;
                }
                code => {
                    let r = (fut.take)(fut.state);
                    (fut.free)(fut.state);
                    fut.state = std::ptr::null_mut();
                    return match (code, std::result::Result::from(r)) {
                        (1, Ok(b)) => Ok(b.iter().copied().collect()),
                        (_, Err(e)) => Err(e[..].to_string()),
                        _ => Err("ffi drive timeout".into()),
                    };
                }
            }
        }
    }

    fn rstr(s: &str) -> RString {
        RString::from(s)
    }

    async fn connect_of(cfg: &S3Cfg) -> (u64, &'static str) {
        let _ = init(host(), RString::from("{}"));
        let out = drive(&mut connect(
            rstr("test"),
            rstr(&serde_json::to_string(cfg).unwrap()),
        ))
        .await
        .expect("connect");
        let h = serde_json::from_slice::<serde_json::Value>(&out).unwrap()["handle"]
            .as_u64()
            .unwrap();
        (h, "keep")
    }

    /// F1/F2/F3 + REQ-F 全生命周期：12MiB 分 2 段（8MiB+4MiB）→ parts 跳段 →
    /// complete 字节一致 → abort 幂等；GET ?uploads 断言无残留。
    #[tokio::test(flavor = "multi_thread")]
    async fn real_multipart_lifecycle() {
        let Some(cfg) = dsn() else { return };
        let (h, _) = connect_of(&cfg).await;
        let key = format!("oj-test/{}.multipart.bin", std::process::id());
        // initiate。
        let out = drive(&mut upload_url(
            h,
            rstr(&key),
            rstr(r#"{"kind":"multipart_initiate"}"#),
        ))
        .await
        .expect("initiate");
        let upload_id: String =
            serde_json::from_slice::<serde_json::Value>(&out).unwrap()["uploadId"]
                .as_str()
                .unwrap()
                .into();
        assert!(!upload_id.is_empty());
        // part 预签名 ×2（partNumber 参与签名——两 URL 必不同）。
        let p1 = drive(&mut upload_url(
            h,
            rstr(&key),
            rstr(&format!(
                r#"{{"kind":"multipart_part","upload_id":"{upload_id}","part_number":1}}"#
            )),
        ))
        .await
        .expect("part1 url");
        let p2 = drive(&mut upload_url(
            h,
            rstr(&key),
            rstr(&format!(
                r#"{{"kind":"multipart_part","upload_id":"{upload_id}","part_number":2}}"#
            )),
        ))
        .await
        .expect("part2 url");
        let u1: String = serde_json::from_slice::<serde_json::Value>(&p1).unwrap()["url"]
            .as_str()
            .unwrap()
            .into();
        let u2: String = serde_json::from_slice::<serde_json::Value>(&p2).unwrap()["url"]
            .as_str()
            .unwrap()
            .into();
        assert_ne!(u1, u2, "partNumber participates in the signature");
        // 直传 part1（8MiB）。
        let part1: Vec<u8> = (0..8 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
        let resp = reqwest::Client::new()
            .put(&u1)
            .body(part1.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200, "presigned part PUT must work");
        // 续传模拟：part1 已传 → multipartParts 列出 part1；跳过后传 part2（4MiB）。
        let parts_out = drive(&mut upload_url(
            h,
            rstr(&key),
            rstr(&format!(
                r#"{{"kind":"multipart_list_parts","upload_id":"{upload_id}"}}"#
            )),
        ))
        .await
        .expect("list parts");
        let parts: Vec<serde_json::Value> = serde_json::from_slice::<serde_json::Value>(&parts_out)
            .unwrap()["parts"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(parts.len(), 1, "only part1 uploaded so far");
        assert_eq!(parts[0]["partNumber"], 1);
        let etag1 = parts[0]["etag"].as_str().unwrap().to_string();
        let part2: Vec<u8> = (0..4 * 1024 * 1024)
            .map(|i| ((i * 7) % 251) as u8)
            .collect();
        let resp = reqwest::Client::new()
            .put(&u2)
            .body(part2.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        // complete（按 partNumber 排序 + etag 校验）；part2 etag 由再列 parts 拿真值
        //（F2 跳段语义的真形态：multipartParts 返回已完成 part，调用方按 etag 提交）。
        let parts_out = drive(&mut upload_url(
            h,
            rstr(&key),
            rstr(&format!(
                r#"{{"kind":"multipart_list_parts","upload_id":"{upload_id}"}}"#
            )),
        ))
        .await
        .expect("list parts 2");
        let parts: Vec<serde_json::Value> = serde_json::from_slice::<serde_json::Value>(&parts_out)
            .unwrap()["parts"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(parts.len(), 2);
        let etag2 = parts.iter().find(|p| p["partNumber"] == 2).unwrap()["etag"]
            .as_str()
            .unwrap()
            .to_string();
        let body = serde_json::json!({
            "kind": "multipart_complete",
            "upload_id": upload_id,
            "parts": [
                {"part_number": 1, "etag": etag1},
                {"part_number": 2, "etag": etag2},
            ],
        })
        .to_string();
        drive(&mut upload_url(h, rstr(&key), rstr(&body)))
            .await
            .expect("complete");
        // 字节一致（F1）。
        let got = drive(&mut get(h, rstr(&key))).await.expect("get");
        let mut whole = part1;
        whole.extend_from_slice(&part2);
        assert_eq!(got.len(), whole.len());
        assert!(
            got == whole,
            "12MiB assembled object must match source bytes"
        );
        // 重复 complete → NoSuchUpload 结构化错误（重试语义文档化的基础）。
        let err = drive(&mut upload_url(h, rstr(&key), rstr(&body)))
            .await
            .unwrap_err();
        assert!(err.starts_with("blob:"), "structured error: {err}");
        // abort 幂等（F3）：已 complete → 「无未完成分片」口径成功。
        drive(&mut upload_url(
            h,
            rstr(&key),
            rstr(&format!(
                r#"{{"kind":"multipart_abort","upload_id":"{upload_id}"}}"#
            )),
        ))
        .await
        .expect("abort idempotent");
        drive(&mut del(h, rstr(&key))).await.expect("del");
        close(h);
    }

    /// REQ-B list：put 3 对象 + prefix 折叠 + token 分页 + 篡改拒绝。
    #[tokio::test(flavor = "multi_thread")]
    async fn real_list_and_token() {
        let Some(cfg) = dsn() else { return };
        let (h, _) = connect_of(&cfg).await;
        let base = format!("oj-test/l{}/", std::process::id());
        for i in 0..3 {
            let k = format!("{base}docs/{i}.txt");
            drive(&mut put(
                h,
                rstr(&k),
                crate::tests::rbytes(format!("v{i}").as_bytes()),
                rstr("text/plain"),
            ))
            .await
            .expect("put");
        }
        drive(&mut put(
            h,
            rstr(&format!("{base}top.txt")),
            crate::tests::rbytes(b"t"),
            rstr("text/plain"),
        ))
        .await
        .expect("put top");
        // 无 delimiter：全部对象。
        let out = drive(&mut list(
            h,
            rstr(&format!(r#"{{"prefix":"{base}","maxKeys":2}}"#)),
        ))
        .await
        .expect("list");
        let v = serde_json::from_slice::<serde_json::Value>(&out).unwrap();
        assert_eq!(
            v["objects"].as_array().unwrap().len(),
            2,
            "maxKeys respected"
        );
        assert_eq!(v["isTruncated"], true);
        // 直调插件：原始游标在 next.s3（宿主信封的 nextContinuationToken 由 op 层签身份）。
        let tok = v["next"]["s3"].as_str().unwrap().to_string();
        // 篡改 token → S3 拒绝 → 结构化参数错误（B3：完整性 = S3 侧拒绝兜底）。
        let bad = format!("{}zz", &tok[..tok.len() - 4]);
        let err = drive(&mut list(
            h,
            rstr(&format!(
                r#"{{"prefix":"{base}","cursor":{{"s3":"{bad}"}}}}"#
            )),
        ))
        .await
        .unwrap_err();
        assert!(err.starts_with("blob:"), "structured: {err}");
        // 正常翻页：第二页含剩余对象。
        let out = drive(&mut list(
            h,
            rstr(&format!(
                r#"{{"prefix":"{base}","maxKeys":100,"cursor":{{"s3":"{tok}"}}}}"#
            )),
        ))
        .await
        .expect("list p2");
        let v2 = serde_json::from_slice::<serde_json::Value>(&out).unwrap();
        assert_eq!(v2["isTruncated"], false);
        // delimiter 折叠。
        let out = drive(&mut list(
            h,
            rstr(&format!(r#"{{"prefix":"{base}","delimiter":"/"}}"#)),
        ))
        .await
        .expect("list fold");
        let v3 = serde_json::from_slice::<serde_json::Value>(&out).unwrap();
        let prefixes: Vec<&str> = v3["prefixes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap())
            .collect();
        assert!(prefixes.contains(&format!("{base}docs/").as_str()));
        for k in [
            format!("{base}docs/0.txt"),
            format!("{base}docs/1.txt"),
            format!("{base}docs/2.txt"),
            format!("{base}top.txt"),
        ] {
            let _ = drive(&mut del(h, rstr(&k))).await;
        }
        close(h);
    }

    /// REQ-C buckets/metadata/versioning + REQ-E url_ex（TTL/disposition）。
    #[tokio::test(flavor = "multi_thread")]
    async fn real_metadata_buckets_url_ex() {
        let Some(cfg) = dsn() else { return };
        let (h, _) = connect_of(&cfg).await;
        // buckets（C 面真相：至少包含本桶）。
        let out = drive(&mut buckets(h, rstr("{}"))).await.expect("buckets");
        let v = serde_json::from_slice::<serde_json::Value>(&out).unwrap();
        let names: Vec<&str> = v["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&cfg.bucket.as_deref().unwrap()), "{names:?}");
        // metadata（C2）：put 带显式 ct 由宿主透传——本插件 content_type 恒 None（S3 侧
        // 对象元数据自管），此处验证 size/etag/lastModified/userMetadata 形状。
        let key = format!("oj-test/m{}.bin", std::process::id());
        drive(&mut put(
            h,
            rstr(&key),
            crate::tests::rbytes(b"hello-meta"),
            rstr("application/octet-stream"),
        ))
        .await
        .expect("put");
        let out = drive(&mut metadata(h, rstr(&key), rstr("{}")))
            .await
            .expect("metadata");
        let v = serde_json::from_slice::<serde_json::Value>(&out).unwrap();
        assert_eq!(v["size"], 10);
        assert!(v["etag"].as_str().is_some());
        assert!(v["lastModifiedMs"].as_u64().unwrap() > 0);
        assert!(v["userMetadata"].is_object());
        // 对象不存在 → not_found（C6）。
        let err = drive(&mut metadata(
            h,
            rstr("oj-test/definitely-missing.bin"),
            rstr("{}"),
        ))
        .await
        .unwrap_err();
        assert!(err.starts_with("blob:notfound:"), "{err}");
        // url_ex（E1/E3）：TTL 60 → URL 带 X-Amz-Expires=60。
        let out = drive(&mut url_ex(h, rstr(&key), rstr(r#"{"expiresIn":60}"#)))
            .await
            .expect("url_ex 60");
        let u: String = serde_json::from_slice::<serde_json::Value>(&out).unwrap()["url"]
            .as_str()
            .unwrap()
            .into();
        assert!(u.contains("X-Amz-Expires=60"), "{u}");
        // disposition + 中文文件名 → response-content-disposition 参与签名。
        let out = drive(&mut url_ex(
            h,
            rstr(&key),
            rstr(r#"{"disposition":"attachment","fileName":"报告.pdf"}"#),
        ))
        .await
        .expect("url_ex disposition");
        let u: String = serde_json::from_slice::<serde_json::Value>(&out).unwrap()["url"]
            .as_str()
            .unwrap()
            .into();
        assert!(u.contains("response-content-disposition="), "{u}");
        // caps 探测（E4）：s3 形态 {604800, true, false}。
        let out = drive(&mut url_ex(h, rstr(&key), rstr(r#"{"kind":"caps"}"#)))
            .await
            .expect("caps");
        let v = serde_json::from_slice::<serde_json::Value>(&out).unwrap();
        assert_eq!(v["maxTtlSeconds"], 604800);
        assert_eq!(v["supportsDisposition"], true);
        assert_eq!(v["returnsUnauthenticatedLink"], false);
        drive(&mut del(h, rstr(&key))).await.expect("del");
        close(h);
    }
    /// REQ-H 回归腿（env-gated，MinIO 实测锁定）：原始逻辑 key（中文/空格/字面 %）
    /// 全链路同口径——put 后物理 key 即原始形态（Path::parse 逐字），list 返回原始
    /// key、原始前缀可匹配，metadata/url/del 同吃原始 key。v0.1.147 的 Path::from
    /// 双重编码形态（%E4%B8%AD…）在本口径下必须**不**命中。
    #[tokio::test(flavor = "multi_thread")]
    async fn real_key_encoding_roundtrip() {
        let Some(cfg) = dsn() else { return };
        let (h, _) = connect_of(&cfg).await;
        let raw = format!("oj-test/enc{}/中文 a%E4.txt", std::process::id());
        // v0.1.147 双重编码口径的等价物（下游曾被迫使用的形态）。
        let legacy_encoded: String = raw
            .replace('%', "%25")
            .chars()
            .map(|c| {
                if c.is_ascii() {
                    c.to_string()
                } else {
                    let mut b = [0u8; 4];
                    c.encode_utf8(&mut b)
                        .bytes()
                        .map(|x| format!("%{x:02X}"))
                        .collect::<String>()
                }
            })
            .collect();

        drive(&mut put(
            h,
            rstr(&raw),
            super::tests::rbytes(b"probe"),
            rstr(""),
        ))
        .await
        .expect("put raw key");

        // list：返回原始 key；原始中文前缀可匹配。
        let prefix = format!("oj-test/enc{}/", std::process::id());
        let l = drive(&mut list(h, rstr(&format!(r#"{{"prefix":"{prefix}"}}"#))))
            .await
            .expect("list");
        let lv: serde_json::Value = serde_json::from_slice(&l).unwrap();
        let keys: Vec<&str> = lv["objects"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|o| o["key"].as_str())
            .collect();
        assert!(
            keys.contains(&raw.as_str()),
            "list must return the raw key: {keys:?}"
        );
        let lp = drive(&mut list(
            h,
            rstr(&format!(r#"{{"prefix":"{}中文"}}"#, prefix)),
        ))
        .await
        .expect("list raw prefix");
        let lpv: serde_json::Value = serde_json::from_slice(&lp).unwrap();
        assert_eq!(
            lpv["objects"].as_array().unwrap().len(),
            1,
            "raw Chinese prefix must match: {lpv}"
        );

        // metadata / url / del 同吃原始 key。
        drive(&mut metadata(h, rstr(&raw), rstr("{}")))
            .await
            .expect("metadata raw key");
        let u = drive(&mut url(h, rstr(&raw))).await.expect("url raw key");
        let link = String::from_utf8_lossy(&u).trim().to_string();
        let resp = reqwest::Client::new().get(&link).send().await.unwrap();
        assert_eq!(resp.status().as_u16(), 200, "presigned GET of raw key");
        // 旧编码形态不再是有效入参（口径已统一到原始 key）。
        assert!(
            drive(&mut metadata(h, rstr(&legacy_encoded), rstr("{}")))
                .await
                .is_err(),
            "legacy double-encoded form must NOT resolve"
        );
        drive(&mut del(h, rstr(&raw))).await.expect("del raw key");
        assert!(
            drive(&mut metadata(h, rstr(&raw), rstr("{}")))
                .await
                .is_err(),
            "deleted"
        );
    }
}

#[cfg(test)]
mod real_s3_versions {
    use super::*;

    /// B4/C5 版本视图腿：`OJ_TEST_S3_VER = endpoint|bucket|region|access|secret|path_style`
    ///（指向开 versioning 的桶）未设 → 诚实 skip。put→overwrite→delete 后断言
    /// DeleteMarker 条目 + versionId 唯一 + isLatest 唯一，lastModifiedMs 倒序。
    #[tokio::test(flavor = "multi_thread")]
    async fn real_versions_view() {
        let Ok(d) = std::env::var("OJ_TEST_S3_VER") else {
            eprintln!("skip: OJ_TEST_S3_VER unset");
            return;
        };
        let p: Vec<&str> = d.split('|').collect();
        if p.len() < 5 {
            eprintln!("skip: OJ_TEST_S3_VER malformed");
            return;
        }
        let cfg = S3Cfg {
            endpoint: Some(p[0].into()),
            bucket: Some(p[1].into()),
            region: Some(p[2].into()),
            access_key: Some(p[3].into()),
            secret_key: Some(p[4].into()),
            path_style: p.get(5).map(|s| *s == "true").unwrap_or(true),
            ..Default::default()
        };
        let _ = init(
            RArc::new(HostContext {
                log: crate::tests::test_log,
                deliver: crate::tests::test_deliver,
            }),
            RString::from("{}"),
        );
        let out = drive(&mut connect(
            RString::from("test"),
            RString::from(serde_json::to_string(&cfg).unwrap()),
        ))
        .await
        .expect("connect");
        let h = serde_json::from_slice::<serde_json::Value>(&out).unwrap()["handle"]
            .as_u64()
            .unwrap();
        let key = format!("oj-test/v{}.txt", std::process::id());
        drive(&mut put(
            h,
            RString::from(key.as_str()),
            crate::tests::rbytes(b"v1"),
            RString::from("text/plain"),
        ))
        .await
        .expect("put v1");
        drive(&mut put(
            h,
            RString::from(key.as_str()),
            crate::tests::rbytes(b"v2-longer"),
            RString::from("text/plain"),
        ))
        .await
        .expect("put v2");
        drive(&mut del(h, RString::from(key.as_str())))
            .await
            .expect("del (write marker)");
        let out = drive(&mut versions(
            h,
            RString::from(key.as_str()),
            RString::from("{}"),
        ))
        .await
        .expect("versions");
        let rows: Vec<serde_json::Value> = serde_json::from_slice::<serde_json::Value>(&out)
            .unwrap()["versions"]
            .as_array()
            .unwrap()
            .clone();
        // 2 版本 + 1 delete marker。
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert!(
            rows[0]["isDeleteMarker"] == true,
            "delete marker must be flagged (latest)"
        );
        assert_eq!(rows[0]["isLatest"], true);
        // isLatest 全列表唯一。
        let latest = rows.iter().filter(|r| r["isLatest"] == true).count();
        assert_eq!(latest, 1);
        // versionId 唯一。
        let mut vids: Vec<&str> = rows
            .iter()
            .map(|r| r["versionId"].as_str().unwrap())
            .collect();
        vids.sort_unstable();
        vids.dedup();
        assert_eq!(vids.len(), 3);
        // 倒序。
        let mss: Vec<u64> = rows
            .iter()
            .map(|r| r["lastModifiedMs"].as_u64().unwrap())
            .collect();
        assert!(mss.windows(2).all(|w| w[0] >= w[1]), "{mss:?}");
        // 清理：逐版本删（abort 语义简单化——版本桶对象删两次清掉真实版本）。
        for _r in &rows {
            let _ = drive(&mut del(h, RString::from(key.as_str()))).await;
        }
        close(h);
    }

    async fn drive(fut: &mut FfiFuture) -> Result<Vec<u8>, String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            match (fut.poll)(fut.state) {
                0 => {
                    if std::time::Instant::now() >= deadline {
                        (fut.free)(fut.state);
                        fut.state = std::ptr::null_mut();
                        return Err("ffi drive timeout".into());
                    }
                    tokio::time::sleep(std::time::Duration::from_micros(100)).await;
                }
                code => {
                    let r = (fut.take)(fut.state);
                    (fut.free)(fut.state);
                    fut.state = std::ptr::null_mut();
                    return match (code, std::result::Result::from(r)) {
                        (1, Ok(b)) => Ok(b.iter().copied().collect()),
                        (_, Err(e)) => Err(e[..].to_string()),
                        _ => Err("ffi drive timeout".into()),
                    };
                }
            }
        }
    }
}
