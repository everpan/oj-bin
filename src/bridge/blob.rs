//! blob 对象存储（OJ-5）：local/s3 双驱动统一 BlobBackend 契约 + key 防穿越。
//! JS 侧 `blob.put/get/del/url`（Extras 注入；未配置报 "blob not configured"）。
//! local 驱动的 content_type：object_store LocalFileSystem 不持久化 attributes——
//! 显式给的写 sidecar（`<key>.ct`），否则按扩展名推断。

#![allow(
    clippy::new_without_default,
    clippy::collapsible_if,
    clippy::redundant_closure,
    clippy::type_complexity
)]
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use async_trait::async_trait;
use deno_core::{JsBuffer, OpState, op2};
use deno_error::JsErrorBox;
use object_store::local::LocalFileSystem;
use object_store::path::Path;
use object_store::{ObjectStoreExt, PutPayload};

use super::{BridgeResult, StableState};

/// blob 后端统一契约（接口隔离；local/s3 可替换）。
#[async_trait]
pub trait BlobBackend: Send + Sync {
    async fn put(&self, key: &str, bytes: &[u8], content_type: Option<&str>) -> BridgeResult<()>;
    async fn get(&self, key: &str) -> BridgeResult<Vec<u8>>;
    async fn del(&self, key: &str) -> BridgeResult<()>;
    /// 下载/外链地址（local = {base}/blob/{key}；s3 = presigned URL）。
    async fn url(&self, key: &str) -> BridgeResult<String>;
    /// 上传直传预签名（ABI 9；op JSON 语义同插件契约）。local 无预签名概念：
    /// 返回 Err，宿主回落直传 PUT 路由。
    async fn upload_url(&self, key: &str, op: &str) -> BridgeResult<serde_json::Value>;
    async fn content_type(&self, key: &str) -> BridgeResult<Option<String>>;
    /// 下载路由直出：Some((bytes, content_type)) 或 302 Location。
    async fn serve(&self, key: &str) -> BridgeResult<BlobServed>;
    /// ---- ABI 10 流式上传（put_stream_*；服务端流式 multipart / PUT 直传落盘）----
    /// 开会话：返回 upload_id。不支持的后端返回 Err（宿主回落整体缓冲 put）。
    async fn put_stream_open(&self, _key: &str, _content_type: Option<&str>) -> BridgeResult<u64> {
        Err("blob backend does not support streaming upload (ABI 10 required)".into())
    }
    /// 追加一块字节。
    async fn put_stream_chunk(&self, _upload_id: u64, _bytes: &[u8]) -> BridgeResult<()> {
        Err("blob backend does not support streaming upload (ABI 10 required)".into())
    }
    /// 提交（local = 临时文件转正 + ct sidecar；s3 = complete multipart）。
    async fn put_stream_finish(&self, _upload_id: u64) -> BridgeResult<()> {
        Err("blob backend does not support streaming upload (ABI 10 required)".into())
    }
    /// 失败清理（s3 abort multipart 防 orphan parts；local 删临时文件）。未知 id
    /// 幂等成功；**已 finish 的会话 abort = Err**（不复写已转正对象；s3 complete 后
    /// NoSuchUpload 同语义，REQ-U5）。
    async fn put_stream_abort(&self, _upload_id: u64) -> BridgeResult<()> {
        Err("blob backend does not support streaming upload (ABI 10 required)".into())
    }

    /// 原始文件名（下载 Content-Disposition 用；U-18 导出产物）。默认 None——
    /// 后端不存元数据则不下发该头（s3 腿尽力口径的缺省形态）。
    async fn filename(&self, _key: &str) -> BridgeResult<Option<String>> {
        Ok(None)
    }
    /// 给在传的流式会话挂原始文件名（local finish 时落 `<key>.filename` sidecar；
    /// 不支持的后端 no-op——下载头照缺）。**已消毒**（无控制字符/引号/路径段）。
    async fn put_stream_filename(&self, _upload_id: u64, _filename: &str) -> BridgeResult<()> {
        Ok(())
    }
    /// 整段 put 路径挂原始文件名（回落路径用；语义同 put_stream_filename）。
    async fn set_filename(&self, _key: &str, _filename: &str) -> BridgeResult<()> {
        Ok(())
    }

    /// ---- ABI 11 服务端搬运 + 区间读 ----
    /// 复制（**src 保留**）。默认实现 `get` + `put`（字节进 V8）——能服务端复制的后端
    /// 必须覆盖，否则大文件搬运白付 2× 峰值。`src == dst` 为 no-op。
    async fn copy(&self, src: &str, dst: &str) -> BridgeResult<()> {
        if src == dst {
            return Ok(());
        }
        let bytes = self.get(src).await?;
        let ct = self.content_type(src).await?;
        self.put(dst, &bytes, ct.as_deref()).await
    }
    /// 搬移（**src 不再存在**）。默认实现 `copy` + `del`。`src == dst` 为 no-op。
    async fn move_to(&self, src: &str, dst: &str) -> BridgeResult<()> {
        if src == dst {
            return Ok(());
        }
        self.copy(src, dst).await?;
        self.del(src).await
    }
    /// 区间读（**短读截断**：`offset + len` 越过尾部只返回实际可读字节；`offset` 已过尾部
    /// 返回空）。默认实现 `get` 全量再切片——支持区间读的后端必须覆盖，否则嗅探也要读全文。
    async fn read_range(&self, key: &str, offset: u64, len: u64) -> BridgeResult<Vec<u8>> {
        let all = self.get(key).await?;
        let size = all.len() as u64;
        let start = offset.min(size) as usize;
        let end = offset.saturating_add(len).min(size) as usize;
        Ok(all[start..end].to_vec())
    }

    /// REQ-F：multipart 上传能力（uploadLimits.multipartSupported 数据源）。
    /// 默认 false；FFI 后端（s3 插件，ABI 同代）为 true。core 内部 trait 方法，非 ABI。
    fn multipart_supported(&self) -> bool {
        false
    }

    // ---- ABI 14（v0.1.147）REQ-B/C/E 新面：默认 = 结构化 not_supported（错误类别
    // 前缀契约，见 oj-plugin-ffi/src/blob.rs）。返回值 = 契约 JSON；op 层包 envelope。

    /// 对象枚举（REQ-B）。opts 已由 op 层校验（maxKeys/token 身份绑定等）；
    /// 返回原始游标页（nextContinuationToken 的身份签名由 op 层做）。
    async fn list(
        &self,
        _opts: &super::blob_meta::ListOpts,
    ) -> BridgeResult<super::blob_meta::ListPage> {
        Err("blob:not_supported: list not implemented for this backend".into())
    }
    /// 桶枚举（REQ-C）。
    async fn buckets(&self) -> BridgeResult<serde_json::Value> {
        Err("blob:not_supported: buckets not implemented for this backend".into())
    }
    /// 桶信息（REQ-C，尽力而为；errors 逐项，不炸整调用）。
    async fn bucket_info(&self, _bucket: &str) -> BridgeResult<serde_json::Value> {
        Err("blob:not_supported: bucketInfo not implemented for this backend".into())
    }
    /// 对象元数据（REQ-C）。对象不存在 = Err(blob:notfound:)。
    async fn metadata(&self, _key: &str) -> BridgeResult<serde_json::Value> {
        Err("blob:not_supported: metadata not implemented for this backend".into())
    }
    /// 对象版本列表（REQ-C）：未开版本/不存在 = `[]`（验收 5 口径）。
    async fn versions(&self, _key: &str) -> BridgeResult<serde_json::Value> {
        Err("blob:not_supported: versions not implemented for this backend".into())
    }
    /// 带参预签名（REQ-E）：`{expiresIn?,disposition?,fileName?}` → `{url}`；
    /// `{"kind":"caps"}` → 能力 JSON。local 后端带 opts = Err（不裸链冒充分享链接）。
    async fn url_ex(&self, _key: &str, _op: &serde_json::Value) -> BridgeResult<serde_json::Value> {
        Err("blob:not_supported: url_ex not implemented for this backend".into())
    }
}

/// serve 结果：内联直出或重定向（s3 presign）。
pub enum BlobServed {
    Bytes(Vec<u8>, Option<String>),
    Redirect(String),
}

/// key 白名单：'/' 分段，每段非空、非 `.`/`..`、不含 `\`/`\0`；整串非空、不以 `/` 开头。
pub fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && !key.starts_with('/')
        && key
            .split('/')
            .all(|s| !s.is_empty() && s != "." && s != ".." && !s.contains(['\\', '\0']))
}

fn os_path(key: &str) -> Result<Path, String> {
    valid_key(key)
        .then(|| Path::from(key))
        .ok_or_else(|| format!("invalid blob key '{key}'"))
}

/// 扩展名 → Content-Type（下载路由用；罕见类型回落 octet-stream）。
fn infer_content_type(key: &str) -> Option<String> {
    let ext = key.rsplit('.').next()?.to_ascii_lowercase();
    Some(
        match ext.as_str() {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "gif" => "image/gif",
            "webp" => "image/webp",
            "svg" => "image/svg+xml",
            "pdf" => "application/pdf",
            "txt" => "text/plain",
            "json" => "application/json",
            "js" | "mjs" => "text/javascript",
            "css" => "text/css",
            "html" | "htm" => "text/html",
            "mp4" => "video/mp4",
            "mp3" => "audio/mpeg",
            "zip" => "application/zip",
            "gz" => "application/gzip",
            _ => return None,
        }
        .to_string(),
    )
}

/// 本地文件系统驱动（object_store LocalFileSystem with_prefix）。
pub struct LocalBlob {
    store: LocalFileSystem,
    root: PathBuf,
    base_url: String,
    /// 注册名（spec §2：下载路由仅服务 "default"，非 default 的 url() 明确报错）。
    name: String,
    /// 流式上传会话（ABI 10；upload_id → 会话）。会话体经 tokio Mutex 独占
    /// （chunk 写盘跨 await，std MutexGuard 不可过界）；std Mutex 只护表本身。
    /// finish 后条目保留为**墓碑**（finished=true）——abort-after-finish = Err；
    /// 墓碑按 FIFO 淘汰（`FINISHED_TOMBSTONE_CAP`），淘汰后的老 id 退回幂等成功。
    uploads: std::sync::Mutex<HashMap<u64, Arc<tokio::sync::Mutex<LocalPutSession>>>>,
    /// finish 到达顺序（墓碑淘汰队列，与 uploads 同锁纪律）。
    finished_order: std::sync::Mutex<VecDeque<u64>>,
    next_upload: std::sync::atomic::AtomicU64,
}

/// 墓碑上限：~400B/条 × 1024 ≈ 0.4MB 封顶；窗口外 abort 的老 id 幂等成功（无害——
/// abort 对已转正对象本就不做任何事，Err 只服务「立即 abort」的调用方排错）。
const FINISHED_TOMBSTONE_CAP: usize = 1024;

/// LocalBlob 流式上传会话：写 `<root>/.oj-tmp-upload-{pid}-{id}`，finish rename 转正。
/// **Drop 守卫**：finish 未跑（abort / 宿主崩溃除外——崩溃留残骸由部署清理）即删临时文件。
struct LocalPutSession {
    tmp: PathBuf,
    final_path: PathBuf,
    key: String,
    ct: Option<String>,
    /// 原始文件名（U-18 导出；finish 时落 `<key>.filename` sidecar → 下载 Content-Disposition）。
    filename: Option<String>,
    /// Some = 仍在写入；finish/abort 时 take（LocalPutSession 实现 Drop，不能 move 出字段）。
    file: Option<tokio::fs::File>,
    finished: bool,
}

impl Drop for LocalPutSession {
    fn drop(&mut self) {
        if !self.finished {
            let _ = std::fs::remove_file(&self.tmp);
        }
    }
}

impl LocalBlob {
    /// root 绝对/相对均可（调用方负责相对 config_dir 绝对化）；url 前缀 = {base}/blob。
    /// 等价 named("default", ...)（直构造不入注册表时保持路由可用语义）。
    pub fn new(root: &std::path::Path, base_url: &str) -> BridgeResult<Self> {
        Self::named("default", root, base_url)
    }

    /// 带注册名构造（装配层经 BlobRegistry::register 时透传注册名）。
    pub fn named(name: &str, root: &std::path::Path, base_url: &str) -> BridgeResult<Self> {
        std::fs::create_dir_all(root).map_err(|e| format!("blob root {}: {e}", root.display()))?;
        Ok(Self {
            store: LocalFileSystem::new_with_prefix(root)
                .map_err(|e| format!("blob root {}: {e}", root.display()))?,
            root: root.to_path_buf(),
            base_url: base_url.trim_end_matches('/').to_string(),
            name: name.to_string(),
            uploads: std::sync::Mutex::new(HashMap::new()),
            finished_order: std::sync::Mutex::new(VecDeque::new()),
            next_upload: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// sidecar 路径（content_type 持久化；local 专属）。
    fn filename_path(&self, key: &str) -> PathBuf {
        self.root.join(format!("{key}.filename"))
    }
    fn ct_path(&self, key: &str) -> PathBuf {
        self.root.join(format!("{key}.ct"))
    }

    /// key → 文件系统绝对路径。**走 `LocalFileSystem` 自己的映射**（URL 段 ⇄ 路径），
    /// 不能手写 `root.join(key)`——key 含空格 / 非 ASCII 时两者的编码结果会分叉，
    /// copy/move 就打不到 `put`/`get` 写的那个文件上。
    fn fs_path(&self, key: &str) -> Result<PathBuf, String> {
        let p = os_path(key)?;
        self.store
            .path_to_filesystem(&p)
            .map_err(|e| format!("invalid blob key '{key}': {e}"))
    }

    /// 把 src 的 content_type 带给 dst（与 `put` 同语义：显式且与推断不同才写 sidecar，
    /// 否则清掉 dst 上的旧 sidecar——避免 dst 继承上一次的 ct）。
    fn carry_ct(&self, src: &str, dst: &str) -> Result<(), String> {
        let ct = std::fs::read_to_string(self.ct_path(src))
            .ok()
            .filter(|s| !s.is_empty());
        match ct
            .as_deref()
            .filter(|ct| infer_content_type(dst).as_deref() != Some(*ct))
        {
            Some(ct) => {
                let p = self.ct_path(dst);
                if let Some(dir) = p.parent() {
                    std::fs::create_dir_all(dir).map_err(|e| format!("blob ct dir: {e}"))?;
                }
                std::fs::write(p, ct).map_err(|e| format!("blob ct write: {e}"))?;
            }
            None => {
                let _ = std::fs::remove_file(self.ct_path(dst));
            }
        }
        Ok(())
    }
}

#[async_trait]
impl BlobBackend for LocalBlob {
    async fn put(&self, key: &str, bytes: &[u8], content_type: Option<&str>) -> BridgeResult<()> {
        let path = os_path(key)?;
        self.store
            .put(&path, PutPayload::from(bytes.to_vec()))
            .await
            .map_err(|e| format!("blob put: {e}"))?;
        // content_type sidecar（显式给的才写；推断可得的省略）。
        match content_type.filter(|ct| infer_content_type(key).as_deref() != Some(*ct)) {
            Some(ct) => {
                let p = self.ct_path(key);
                if let Some(dir) = p.parent() {
                    std::fs::create_dir_all(dir).map_err(|e| format!("blob ct dir: {e}"))?;
                }
                std::fs::write(p, ct).map_err(|e| format!("blob ct write: {e}"))?;
            }
            None => {
                let _ = std::fs::remove_file(self.ct_path(key));
            }
        }
        Ok(())
    }

    async fn get(&self, key: &str) -> BridgeResult<Vec<u8>> {
        let path = os_path(key)?;
        let r = self
            .store
            .get(&path)
            .await
            .map_err(|e| format!("blob get: {e}"))?;
        Ok(r.bytes()
            .await
            .map_err(|e| format!("blob get: {e}"))?
            .to_vec())
    }

    async fn del(&self, key: &str) -> BridgeResult<()> {
        let path = os_path(key)?;
        // 幂等：key 不存在视为删除成功（object_store NotFound 吞掉）。
        match self.store.delete(&path).await {
            Ok(()) => {}
            Err(object_store::Error::NotFound { .. }) => {}
            Err(e) => return Err(format!("blob del: {e}").into()),
        }
        let _ = std::fs::remove_file(self.ct_path(key));
        Ok(())
    }

    async fn url(&self, key: &str) -> BridgeResult<String> {
        os_path(key)?;
        if self.name != "default" {
            return Err(format!(
                "blob url() is only available for the 'default' backend (backend '{}': use get() or an s3 presign)",
                self.name
            )
            .into());
        }
        Ok(format!("{}/blob/{key}", self.base_url))
    }

    async fn upload_url(&self, key: &str, _op: &str) -> BridgeResult<serde_json::Value> {
        os_path(key)?;
        Err("local blob backend has no upload presign; use the direct PUT upload route".into())
    }

    async fn content_type(&self, key: &str) -> BridgeResult<Option<String>> {
        os_path(key)?;
        Ok(std::fs::read_to_string(self.ct_path(key))
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| infer_content_type(key)))
    }

    async fn serve(&self, key: &str) -> BridgeResult<BlobServed> {
        Ok(BlobServed::Bytes(
            self.get(key).await?,
            self.content_type(key).await?,
        ))
    }

    /// 流式上传（ABI 10）：临时文件 append → finish rename 转正 + ct sidecar。
    /// 临时文件名带 pid+序号防并发互踩；Drop 守卫兜底清理（finish/abort 漏调也不泄漏）。
    async fn filename(&self, key: &str) -> BridgeResult<Option<String>> {
        os_path(key)?;
        let p = self.filename_path(key);
        match std::fs::read_to_string(&p) {
            Ok(v) if !v.is_empty() => Ok(Some(v)),
            Ok(_) | Err(_) => Ok(None), // 无 sidecar = 无原名（尽力口径）
        }
    }

    async fn set_filename(&self, key: &str, filename: &str) -> BridgeResult<()> {
        os_path(key)?;
        let p = self.filename_path(key);
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("blob filename dir: {e}"))?;
        }
        std::fs::write(p, filename).map_err(|e| format!("blob filename write: {e}"))?;
        Ok(())
    }

    async fn put_stream_open(&self, key: &str, content_type: Option<&str>) -> BridgeResult<u64> {
        os_path(key)?;
        let id = self
            .next_upload
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let tmp = self
            .root
            .join(format!(".oj-tmp-upload-{}-{}", std::process::id(), id));
        let file = tokio::fs::File::create(&tmp)
            .await
            .map_err(|e| format!("blob put_stream_open: {e}"))?;
        self.uploads.lock().unwrap().insert(
            id,
            Arc::new(tokio::sync::Mutex::new(LocalPutSession {
                tmp: tmp.clone(),
                final_path: self.root.join(key),
                key: key.to_string(),
                ct: content_type.map(str::to_string),
                filename: None,
                file: Some(file),
                finished: false,
            })),
        );
        Ok(id)
    }

    async fn put_stream_filename(&self, upload_id: u64, filename: &str) -> BridgeResult<()> {
        let s = {
            let m = self.uploads.lock().unwrap();
            m.get(&upload_id)
                .cloned()
                .ok_or_else(|| format!("blob put_stream_filename: unknown upload {upload_id}"))?
        };
        s.lock().await.filename = Some(filename.to_string());
        Ok(())
    }

    async fn put_stream_chunk(&self, upload_id: u64, bytes: &[u8]) -> BridgeResult<()> {
        use tokio::io::AsyncWriteExt;
        let s = {
            let m = self.uploads.lock().unwrap();
            m.get(&upload_id)
                .cloned()
                .ok_or_else(|| format!("blob put_stream_chunk: unknown upload {upload_id}"))?
        };
        let mut g = s.lock().await;
        g.file
            .as_mut()
            .ok_or_else(|| format!("blob put_stream_chunk: upload {upload_id} already closed"))?
            .write_all(bytes)
            .await
            .map_err(|e| format!("blob put_stream_chunk: {e}"))?;
        Ok(())
    }

    async fn put_stream_finish(&self, upload_id: u64) -> BridgeResult<()> {
        use tokio::io::AsyncWriteExt;
        // 条目**不移除**：成功后保留为 finished 墓碑（abort-after-finish = Err，REQ-U5）；
        // 失败路径只移除非墓碑会话（finished=false）→ Arc 释放时 Drop 守卫删临时文件；
        // 墓碑失败（二次 finish 的 already closed）保墓碑，否则 abort-after-finish
        // 退化为幂等成功。
        let s = {
            let m = self.uploads.lock().unwrap();
            m.get(&upload_id)
                .cloned()
                .ok_or_else(|| format!("blob put_stream_finish: unknown upload {upload_id}"))?
        };
        // finished 快照先于任何 take（锁整段持有，失败臂据此决定是否移除）。
        let mut g = s.lock().await;
        let tombstone = g.finished;
        let res: BridgeResult<()> = async {
            let mut file = g.file.take().ok_or_else(|| {
                format!("blob put_stream_finish: upload {upload_id} already closed")
            })?;
            file.flush()
                .await
                .map_err(|e| format!("blob put_stream_finish: {e}"))?;
            file.sync_all()
                .await
                .map_err(|e| format!("blob put_stream_finish: {e}"))?;
            drop(file);
            // 目标父目录可能不存在（object_store put 自建目录；rename 不会）→ 先建。
            if let Some(dir) = g.final_path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| format!("blob put_stream_finish: {e}"))?;
            }
            std::fs::rename(&g.tmp, &g.final_path)
                .map_err(|e| format!("blob put_stream_finish: {e}"))?;
            // ct sidecar：与 put() 同语义（显式给的且与推断不同才写；否则清掉旧 sidecar）。
            let key = g.key.clone();
            match g
                .ct
                .as_deref()
                .filter(|ct| infer_content_type(&key).as_deref() != Some(*ct))
            {
                Some(ct) => {
                    let p = self.ct_path(&key);
                    if let Some(dir) = p.parent() {
                        std::fs::create_dir_all(dir).map_err(|e| format!("blob ct dir: {e}"))?;
                    }
                    std::fs::write(p, ct).map_err(|e| format!("blob ct write: {e}"))?;
                }
                None => {
                    let _ = std::fs::remove_file(self.ct_path(&key));
                }
            }
            // 原始文件名 sidecar（显式给才写；没有则清掉旧值，避免改名后继承）。
            match g.filename.take() {
                Some(name) => {
                    let p = self.filename_path(&key);
                    if let Some(dir) = p.parent() {
                        std::fs::create_dir_all(dir)
                            .map_err(|e| format!("blob filename dir: {e}"))?;
                    }
                    std::fs::write(p, name).map_err(|e| format!("blob filename write: {e}"))?;
                }
                None => {
                    let _ = std::fs::remove_file(self.filename_path(&key));
                }
            }
            g.finished = true; // Drop 守卫不再删（tmp 已 rename 走，此处防御语义）
            Ok(())
        }
        .await;
        if res.is_ok() {
            // 墓碑登记 + FIFO 淘汰超限老墓碑（淘汰的会话 finished=true，Drop 不删 tmp）。
            let mut order = self.finished_order.lock().unwrap();
            order.push_back(upload_id);
            while order.len() > FINISHED_TOMBSTONE_CAP {
                let old = order.pop_front().unwrap();
                self.uploads.lock().unwrap().remove(&old);
            }
        } else if !tombstone {
            self.uploads.lock().unwrap().remove(&upload_id);
        }
        res
    }

    async fn put_stream_abort(&self, upload_id: u64) -> BridgeResult<()> {
        // 已 finish 的墓碑 → Err（REQ-U5：不复写已转正对象；s3 NoSuchUpload 同语义）；
        // 未知 id（未开过/墓碑已淘汰）幂等成功（trait 契约）。
        let s = self.uploads.lock().unwrap().get(&upload_id).cloned();
        if let Some(s) = s {
            let mut g = s.lock().await;
            if g.finished {
                return Err(
                    format!("blob put_stream_abort: upload {upload_id} already finished").into(),
                );
            }
            // active 会话：remove 后（在途 chunk 释放 Arc 时）Drop 守卫删临时文件。
            self.uploads.lock().unwrap().remove(&upload_id);
            g.file.take(); // 先关句柄；finished 保持 false → 会话释放时 Drop 守卫删 tmp
        }
        Ok(())
    }

    /// ABI 11 复制：**字节不进 V8**——`fs::copy`（内核 copy_file_range，页缓存级）。
    /// src 不存在即报错；`src == dst` 是 no-op（`fs::copy` 同文件语义未定义，会截断）。
    async fn copy(&self, src: &str, dst: &str) -> BridgeResult<()> {
        let s = self.fs_path(src)?;
        let d = self.fs_path(dst)?;
        if s == d {
            return Ok(());
        }
        if let Some(dir) = d.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("blob copy: {e}"))?;
        }
        std::fs::copy(&s, &d).map_err(|e| format!("blob copy: {e}"))?;
        self.carry_ct(src, dst)?;
        Ok(())
    }

    /// ABI 11 搬移：同父目录走 `fs::rename`（原子、零字节搬运）；跨目录 copy + unlink。
    /// src 不存在即报错（rename/copy 的 NotFound 直接透出）。
    async fn move_to(&self, src: &str, dst: &str) -> BridgeResult<()> {
        let s = self.fs_path(src)?;
        let d = self.fs_path(dst)?;
        if s == d {
            return Ok(());
        }
        if let Some(dir) = d.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("blob move: {e}"))?;
        }
        if s.parent() == d.parent() {
            std::fs::rename(&s, &d).map_err(|e| format!("blob move: {e}"))?;
        } else {
            std::fs::copy(&s, &d).map_err(|e| format!("blob move: {e}"))?;
            std::fs::remove_file(&s).map_err(|e| format!("blob move: {e}"))?;
        }
        self.carry_ct(src, dst)?;
        let _ = std::fs::remove_file(self.ct_path(src));
        Ok(())
    }

    /// ABI 11 区间读：seek + 定长读，**短读截断**（越尾只读到 EOF，offset 过尾返回空）。
    async fn read_range(&self, key: &str, offset: u64, len: u64) -> BridgeResult<Vec<u8>> {
        use tokio::io::{AsyncReadExt, AsyncSeekExt};
        let p = self.fs_path(key)?;
        let mut f = tokio::fs::File::open(&p)
            .await
            .map_err(|e| format!("blob readRange: {e}"))?;
        let size = f
            .metadata()
            .await
            .map_err(|e| format!("blob readRange: {e}"))?
            .len();
        let start = offset.min(size);
        let end = offset.saturating_add(len).min(size);
        let n = end.saturating_sub(start) as usize;
        let mut buf = vec![0u8; n];
        if n > 0 {
            f.seek(std::io::SeekFrom::Start(start))
                .await
                .map_err(|e| format!("blob readRange: {e}"))?;
            f.read_exact(&mut buf)
                .await
                .map_err(|e| format!("blob readRange: {e}"))?;
        }
        Ok(buf)
    }

    // ---- ABI 14（REQ-B/C/E）local 形态 ----

    /// 枚举：目录游走（层级字典序；sidecar/临时文件过滤）。includeVersions → 当前
    /// 视图（REQ 明文：未开版本的桶返回当前视图不报错）。
    async fn list(
        &self,
        opts: &super::blob_meta::ListOpts,
    ) -> BridgeResult<super::blob_meta::ListPage> {
        let after = match &opts.cursor {
            Some(super::blob_meta::Cursor::Local { after }) => after.clone(),
            Some(super::blob_meta::Cursor::S3 { .. }) => {
                return Err("blob:param: continuationToken does not belong to this backend".into());
            }
            None => None,
        };
        let (objects, prefixes, truncated) = super::blob_meta::walk_local(&self.root, opts, after)
            .map_err(|e| format!("blob list: {e}"))?;
        let objects: Vec<serde_json::Value> = objects
            .iter()
            .map(|e| {
                serde_json::json!({
                    "key": e.key, "size": e.size, "lastModifiedMs": e.mtime_ms,
                })
            })
            .collect();
        // 截断时的原始游标 = 本页最后一条产出（objects 与 prefixes 合序的最后项——
        // walk 按产出顺序，两列表各自最后一条取 key 序较大者）。
        let raw_next = if truncated {
            let o_last = objects
                .last()
                .map(|o| o["key"].as_str().unwrap_or_default().to_string());
            let p_last = prefixes.last().cloned();
            let after = match (o_last, p_last) {
                (Some(o), Some(p)) => {
                    if o.as_str().max(p.as_str()) == o.as_str() {
                        ('o', o)
                    } else {
                        ('p', p)
                    }
                }
                (Some(o), None) => ('o', o),
                (None, Some(p)) => ('p', p),
                (None, None) => {
                    return Err("blob:list: truncated page with no entries".into());
                }
            };
            Some(super::blob_meta::RawNext::Local { after })
        } else {
            None
        };
        Ok(super::blob_meta::ListPage {
            objects,
            prefixes,
            raw_next,
            is_truncated: truncated,
        })
    }

    /// 桶枚举：装配真相 = 单根（R10 裁决——不编造 not_supported）。
    async fn buckets(&self) -> BridgeResult<serde_json::Value> {
        Ok(serde_json::json!({"buckets": [{"name": self.name}]}))
    }

    /// 桶信息：versioning Unknown + not_supported 逐项 errors（REQ-C local 口径）。
    async fn bucket_info(&self, _bucket: &str) -> BridgeResult<serde_json::Value> {
        Ok(serde_json::json!({
            "versioning": "Unknown",
            "errors": [
                {"field": "versioning", "code": "not_supported", "message": "local backend has no versioning"},
                {"field": "encryption", "code": "not_supported", "message": "local backend has no server-side encryption"},
                {"field": "lifecycleRules", "code": "not_supported", "message": "local backend has no lifecycle rules"}
            ]
        }))
    }

    /// 元数据：stat + `.ct` sidecar（可推导字段如实回显，其余逐项 errors——不编造值）。
    async fn metadata(&self, key: &str) -> BridgeResult<serde_json::Value> {
        let fs_path = self
            .fs_path(key)
            .map_err(|e| format!("blob:notfound: metadata: {e}"))?;
        let md = tokio::fs::metadata(&fs_path)
            .await
            .map_err(|_| format!("blob:notfound: metadata: object '{key}' not found"))?;
        let last_modified_ms = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let ct = std::fs::read_to_string(self.ct_path(key))
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| infer_content_type(key));
        Ok(serde_json::json!({
            "contentType": ct,
            "size": md.len(),
            "lastModifiedMs": last_modified_ms,
            "userMetadata": {},
            "errors": [
                {"field": "etag", "code": "not_supported", "message": "local backend does not store etags"},
                {"field": "storageClass", "code": "not_supported", "message": "local backend has no storage classes"},
                {"field": "encryption", "code": "not_supported", "message": "local backend has no server-side encryption"},
                {"field": "checksums", "code": "not_supported", "message": "local backend does not store checksums"},
                {"field": "versionId", "code": "not_supported", "message": "local backend has no versioning"},
                {"field": "userMetadata", "code": "not_supported", "message": "local backend stores no user metadata"}
            ]
        }))
    }

    /// 版本：local 无版本 → `[]`（REQ-C 验收 5 口径，与「未开版本的桶」一致）。
    async fn versions(&self, _key: &str) -> BridgeResult<serde_json::Value> {
        Ok(serde_json::json!({"versions": []}))
    }

    /// 带参预签名：local 无 TTL/disposition——带 opts = 结构化 not_supported（不裸链
    /// 冒充分享链接）；caps 探测如实申报（免鉴权直链 = true）。
    async fn url_ex(&self, key: &str, op: &serde_json::Value) -> BridgeResult<serde_json::Value> {
        // caps 探测的 key 是宿主占位空串——先答能力再验 key（与 s3 插件同口径；
        // 顺序反了会让 caps 必挂 os_path("") 落静默兜底，如实申报被吞）。
        if op["kind"].as_str() == Some("caps") {
            return Ok(serde_json::json!({
                "maxTtlSeconds": 0, "supportsDisposition": false, "returnsUnauthenticatedLink": true
            }));
        }
        os_path(key)?;
        Err("blob:not_supported: local blob backend has no presign TTL or disposition (use the default url or the host-authenticated /blob/ route)".into())
    }
}

// S3 驱动 Task 4.2 迁出：`oj-blob-s3` cdylib 插件承载（core 只留 LocalBlob）。

/// blob 轴注册表（键选式，命名多后端，spec §2）。注册全部发生在装配期（&mut self），装进 Arc 后不可变。
pub struct BlobRegistry {
    inner: crate::bridge::NamedRegistry<dyn BlobBackend>,
}

#[allow(clippy::new_without_default)]
impl BlobRegistry {
    // 不走 derive(Default)：getter default() 与 Default::default() 撞名。
    pub fn new() -> Self {
        Self {
            inner: crate::bridge::NamedRegistry::new(),
        }
    }
    /// 任意名字可注册；重名 fail fast（NamedRegistry 语义）。
    /// 配置声明了名字但装配时无对应后端 → 启动期报错（装配层职责，spec §2）。
    pub fn register(&mut self, name: &str, b: Arc<dyn BlobBackend>) -> BridgeResult<()> {
        self.inner.register(name, b)
    }
    /// 设置默认别名：字面 `blob("default")` 解析到 `name`（CLI `--blob` 选源）。
    /// `name` 不存在 → fail-fast。
    pub fn set_default_alias(&mut self, name: &str) -> BridgeResult<()> {
        self.inner.set_default_alias(name)
    }
    pub fn default(&self) -> Option<Arc<dyn BlobBackend>> {
        self.inner.default()
    }
    pub fn get(&self, name: &str) -> Option<Arc<dyn BlobBackend>> {
        self.inner.get(name)
    }
    pub fn names(&self) -> Vec<String> {
        self.inner.names().map(str::to_string).collect()
    }
}

/// 装配/测试共用：单个后端注册为 "default" 的注册表。
pub fn registry_with_default(b: Arc<dyn BlobBackend>) -> Arc<BlobRegistry> {
    let mut r = BlobRegistry::new();
    // 全新空注册表注册 default 必成功。
    r.register("default", b).unwrap();
    Arc::new(r)
}

/// 按名取后端（spec §2）：default 经别名解析（CLI `--blob` 选源）；default 缺失保留旧文案；
/// 其余名字静态 miss 后走动态臂（REQ-A，租户作用域），动态 miss 与静态 miss 文案区分。
pub(crate) fn backend_named(
    state: &OpState,
    name: &str,
) -> Result<Arc<dyn BlobBackend>, JsErrorBox> {
    let st = state.borrow::<Arc<StableState>>().clone();
    if name == "default" {
        return st.blobs.default().ok_or_else(|| {
            JsErrorBox::generic("blob not configured (config blob: section missing)".to_string())
        });
    }
    if let Some(b) = st.blobs.get(name) {
        return Ok(b);
    }
    // 动态臂：当前租户名空间（tenant_id 由服务端派生注入 ReqState，不接受调用方自报）。
    let tenant = state.borrow::<super::ReqState>().req.tenant_id.clone();
    if let Some(b) = st.blob_dynamic.get(tenant.as_deref(), name) {
        return Ok(b);
    }
    if st.blob_dynamic.cfg().allow {
        // 动态开关开启：miss 更可能是「未注册/已注销」而非配置缺失（评审：动态 miss 单独文案）。
        Err(JsErrorBox::generic(format!(
            "blob backend '{name}' not registered (blob.register it, or declare it in config blob.backends)"
        )))
    } else {
        Err(JsErrorBox::generic(format!(
            "blob backend '{name}' not configured (config blob.backends.{name} missing)"
        )))
    }
}

/// blob.put(key, bytes, contentType?)。
#[op2]
pub async fn op_blob_put(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
    #[string] key: String,
    #[buffer] bytes: JsBuffer,
    #[string] content_type: Option<String>,
) -> Result<bool, JsErrorBox> {
    let b = { backend_named(&state.borrow(), &name)? };
    b.put(&key, &bytes, content_type.as_deref())
        .await
        .map_err(|e| JsErrorBox::generic(e.to_string()))?;
    Ok(true)
}

/// blob.get(key) → Uint8Array。
#[op2]
#[buffer]
pub async fn op_blob_get(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
    #[string] key: String,
) -> Result<Vec<u8>, JsErrorBox> {
    let b = { backend_named(&state.borrow(), &name)? };
    b.get(&key)
        .await
        .map_err(|e| JsErrorBox::generic(e.to_string()))
}

/// blob.del(key)（幂等）。
#[op2]
pub async fn op_blob_del(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
    #[string] key: String,
) -> Result<bool, JsErrorBox> {
    let b = { backend_named(&state.borrow(), &name)? };
    b.del(&key)
        .await
        .map_err(|e| JsErrorBox::generic(e.to_string()))?;
    Ok(true)
}

/// blob.url(key) → 下载地址。
#[op2]
#[string]
pub async fn op_blob_url(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
    #[string] key: String,
) -> Result<String, JsErrorBox> {
    let b = { backend_named(&state.borrow(), &name)? };
    b.url(&key)
        .await
        .map_err(|e| JsErrorBox::generic(e.to_string()))
}

/// blob.uploadUrl(key, opts?) → 上传直传预签名 JSON（v0.1.30，ABI 9）。
/// opts 缺省 `{"kind":"put"}`；s3 后端返回预签名 PUT URL（15min），local 后端抛错
/// （"local blob backend has no upload presign; use the direct PUT upload route"——
/// 直传用 `PUT {base}/blob/{key}` 路由）。
#[op2]
#[string]
pub async fn op_blob_upload_url(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
    #[string] key: String,
    #[string] op: Option<String>,
) -> Result<String, JsErrorBox> {
    let b = { backend_named(&state.borrow(), &name)? };
    // REQ 面 kind:"multipart" → 线协议 kind:"multipart_initiate"（JS 接口名与插件
    // op kind 名解耦；v0.1.147 真机冒烟发现的翻译缺口）。按解析后的 kind 判定——
    // 子串匹配会漏带空白的 `{"kind": "multipart"}`。
    let op = match op.as_deref() {
        Some(s) => {
            let mut v: serde_json::Value = serde_json::from_str(s)
                .map_err(|e| JsErrorBox::generic(format!("blob uploadUrl: bad opts JSON: {e}")))?;
            if v["kind"].as_str() == Some("multipart") {
                v["kind"] = serde_json::Value::String("multipart_initiate".into());
                serde_json::to_string(&v).map_err(|e| JsErrorBox::generic(e.to_string()))?
            } else {
                s.to_string()
            }
        }
        None => r#"{"kind":"put"}"#.into(),
    };
    let v = b
        .upload_url(&key, &op)
        .await
        .map_err(|e| JsErrorBox::generic(e.to_string()))?;
    serde_json::to_string(&v).map_err(|e| JsErrorBox::generic(e.to_string()))
}

/// blob.contentType(key) → content-type 字符串；缺失/无 sidecar/无法推断扩展名时返回空串。
#[op2]
#[string]
pub async fn op_blob_content_type(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
    #[string] key: String,
) -> Result<String, JsErrorBox> {
    let b = { backend_named(&state.borrow(), &name)? };
    let ct = b
        .content_type(&key)
        .await
        .map_err(|e| JsErrorBox::generic(e.to_string()))?;
    Ok(ct.unwrap_or_default())
}

/// JS number（f64）→ u64 偏移/长度。NaN / 无穷 / 负数 / 非整数一律拒绝——数据截断比静默
/// 取整安全（offset 传 `1.5` 说明调用方算错了）。
fn num_to_u64(v: f64, what: &str) -> Result<u64, JsErrorBox> {
    if !v.is_finite() || v < 0.0 || v.fract() != 0.0 {
        return Err(JsErrorBox::generic(format!(
            "blob readRange: {what} must be a non-negative integer (got {v})"
        )));
    }
    Ok(v as u64)
}

/// blob.copy(src, dst)（ABI 11，v0.1.47）：**src 保留**。local = `fs::copy`，s3 = CopyObject；
/// 不支持服务端复制的后端回落 `get` + `put`（字节进 V8，仅作能力保险）。
#[op2]
pub async fn op_blob_copy(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
    #[string] src: String,
    #[string] dst: String,
) -> Result<bool, JsErrorBox> {
    let b = { backend_named(&state.borrow(), &name)? };
    b.copy(&src, &dst)
        .await
        .map_err(|e| JsErrorBox::generic(e.to_string()))?;
    Ok(true)
}

/// blob.move(src, dst)（ABI 11，v0.1.47）：**src 不再存在**。local 同目录 = `fs::rename`
/// （原子、零字节），跨目录 = copy + unlink；s3 = CopyObject + DeleteObject。
#[op2]
pub async fn op_blob_move(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
    #[string] src: String,
    #[string] dst: String,
) -> Result<bool, JsErrorBox> {
    let b = { backend_named(&state.borrow(), &name)? };
    b.move_to(&src, &dst)
        .await
        .map_err(|e| JsErrorBox::generic(e.to_string()))?;
    Ok(true)
}

/// blob.readRange(key, offset, len) → Uint8Array（ABI 11，v0.1.47）：**短读截断**——
/// `offset + len` 越尾只读到 EOF，offset 过尾返回空数组。后端不支持区间读时回落
/// `get` 全量再切片（local/s3 均原生支持，回落只是保险）。
#[op2]
#[buffer]
pub async fn op_blob_read_range(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
    #[string] key: String,
    offset: f64,
    len: f64,
) -> Result<Vec<u8>, JsErrorBox> {
    let b = { backend_named(&state.borrow(), &name)? };
    let (offset, len) = (num_to_u64(offset, "offset")?, num_to_u64(len, "len")?);
    b.read_range(&key, offset, len)
        .await
        .map_err(|e| JsErrorBox::generic(e.to_string()))
}

// ---- REQ-U5（v0.1.151 P2）chunk 写侧：ABI 10 put_stream 族首个 JS 面（此前只有
// 服务端 PUT 直传/导出在用）。薄包 backend_named + trait；错误信封同 read_range
// （直接抛 op 文案，不走 blobUnwrap 结构化信封）----

/// blob.putStreamOpen(key, contentType?) -> uploadId（BigInt 会话句柄，JS 侧不透明）。
#[op2]
#[bigint]
pub async fn op_blob_put_stream_open(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
    #[string] key: String,
    #[string] content_type: Option<String>,
) -> Result<u64, JsErrorBox> {
    let b = { backend_named(&state.borrow(), &name)? };
    b.put_stream_open(&key, content_type.as_deref())
        .await
        .map_err(|e| JsErrorBox::generic(e.to_string()))
}

/// blob.putStreamChunk(uploadId, bytes)：逐块追加。**8MiB/笔上限**在触碰后端之前
/// 判（冻结文案，docs/devkit 错误表对齐）——超限会话留给调用方 abort 清理。
#[op2]
pub async fn op_blob_put_stream_chunk(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
    #[bigint] upload_id: u64,
    #[buffer] bytes: JsBuffer,
) -> Result<(), JsErrorBox> {
    if bytes.len() > 8 * 1024 * 1024 {
        return Err(JsErrorBox::generic(
            "blob put_stream_chunk: chunk exceeds 8MiB limit".to_string(),
        ));
    }
    let b = { backend_named(&state.borrow(), &name)? };
    b.put_stream_chunk(upload_id, &bytes)
        .await
        .map_err(|e| JsErrorBox::generic(e.to_string()))
}

/// blob.putStreamFinish(uploadId)：提交（local = 临时文件转正 + ct sidecar）。
#[op2]
pub async fn op_blob_put_stream_finish(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
    #[bigint] upload_id: u64,
) -> Result<(), JsErrorBox> {
    let b = { backend_named(&state.borrow(), &name)? };
    b.put_stream_finish(upload_id)
        .await
        .map_err(|e| JsErrorBox::generic(e.to_string()))
}

/// blob.putStreamAbort(uploadId)：失败清理（local 删临时文件）。
#[op2]
pub async fn op_blob_put_stream_abort(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
    #[bigint] upload_id: u64,
) -> Result<(), JsErrorBox> {
    let b = { backend_named(&state.borrow(), &name)? };
    b.put_stream_abort(upload_id)
        .await
        .map_err(|e| JsErrorBox::generic(e.to_string()))
}

// ---- REQ-F（v0.1.147）multipart 上传面：走既有 upload_url op JSON（五态，插件契约
// 见 oj-plugin-ffi/src/blob.rs）。local 后端 upload_url 对 multipart 一律 Err（结构化
// not_supported 信封）。错误信封同 blob_dynamic（R11）。----

/// multipart op JSON 组装 + upload_url 调用 + 信封包装（五态共用）。
async fn multipart_op(
    state: Rc<RefCell<OpState>>,
    name: String,
    key: String,
    op: serde_json::Value,
) -> Result<String, JsErrorBox> {
    let b = { backend_named(&state.borrow(), &name)? };
    let v = match b.upload_url(&key, &op.to_string()).await {
        Ok(v) => v,
        Err(e) => return Ok(super::blob_dynamic::prefixed_err_envelope(e.to_string())),
    };
    let mut env = serde_json::json!({"ok": true});
    if let serde_json::Value::Object(map) = v {
        for (k, val) in map {
            env[k] = val;
        }
    }
    Ok(env.to_string())
}

/// blob.uploadPartUrl(key, uploadId, partNumber, name?) → 预签名 PUT URL
///（partNumber/uploadId 参与签名；TTL 15min）。
#[op2]
#[string]
pub async fn op_blob_upload_part_url(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
    #[string] key: String,
    #[string] upload_id: String,
    part_number: f64,
) -> Result<String, JsErrorBox> {
    let pn = match num_to_u64(part_number, "partNumber") {
        Ok(v) => v,
        Err(e) => {
            return Ok(super::blob_dynamic::envelope_err("param", e.to_string()));
        }
    };
    if !(1..=10000).contains(&pn) {
        return Ok(super::blob_dynamic::envelope_err(
            "param",
            "blob.uploadPartUrl: partNumber must be 1..=10000".into(),
        ));
    }
    multipart_op(
        state,
        name,
        key,
        serde_json::json!({"kind":"multipart_part","upload_id":upload_id,"part_number":pn}),
    )
    .await
}

/// blob.multipartParts(key, uploadId, name?) → 已完成分片（断点续传数据源）。
#[op2]
#[string]
pub async fn op_blob_multipart_parts(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
    #[string] key: String,
    #[string] upload_id: String,
) -> Result<String, JsErrorBox> {
    multipart_op(
        state,
        name,
        key,
        serde_json::json!({"kind":"multipart_list_parts","upload_id":upload_id}),
    )
    .await
}

/// blob.multipartComplete(key, uploadId, parts, name?) → 提交（按 partNumber 排序在
/// 插件侧强制；重复 partNumber 参数错误）。
#[op2]
#[string]
pub async fn op_blob_multipart_complete(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
    #[string] key: String,
    #[string] upload_id: String,
    #[string] parts: String,
) -> Result<String, JsErrorBox> {
    let parts: serde_json::Value = serde_json::from_str(&parts)
        .map_err(|e| JsErrorBox::generic(format!("blob.multipartComplete: bad parts JSON: {e}")))?;
    // JS 面 camelCase（partNumber）→ 线协议 snake_case（part_number）。
    let norm: Vec<serde_json::Value> = parts
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|p| {
            serde_json::json!({
                "part_number": p.get("partNumber").or_else(|| p.get("part_number")).cloned().unwrap_or(serde_json::Value::from(0)),
                "etag": p.get("etag").cloned().unwrap_or_default(),
            })
        })
        .collect();
    multipart_op(
        state,
        name,
        key,
        serde_json::json!({"kind":"multipart_complete","upload_id":upload_id,"parts":norm}),
    )
    .await
}

/// blob.multipartAbort(key, uploadId, name?) → 幂等（该 uploadId 无未完成分片即成功）。
#[op2]
#[string]
pub async fn op_blob_multipart_abort(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
    #[string] key: String,
    #[string] upload_id: String,
) -> Result<String, JsErrorBox> {
    multipart_op(
        state,
        name,
        key,
        serde_json::json!({"kind":"multipart_abort","upload_id":upload_id}),
    )
    .await
}

/// blob.uploadLimits(name?) → `{maxBytes, maxPartBytes, multipartSupported}`。
/// **文档口径**：multipart 走预签名 URL 不经宿主——maxBytes 是咨询值（直传 PUT 才有
/// 服务端硬顶）；multipartSupported = 后端能力（local false / FFI s3 true）。
#[op2]
#[string]
pub async fn op_blob_upload_limits(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
) -> Result<String, JsErrorBox> {
    let (max_bytes, max_part_bytes, supported) = {
        let g = state.borrow();
        let (mb, pb) = g.borrow::<Arc<StableState>>().blob_upload_limits;
        let b = backend_named(&g, &name)?;
        (mb, pb, b.multipart_supported())
    };
    Ok(serde_json::json!({"ok": true, "maxBytes": max_bytes, "maxPartBytes": max_part_bytes, "multipartSupported": supported}).to_string())
}

#[cfg(test)]
#[path = "blob_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "blob_extra_tests.rs"]
mod extra_tests;

#[cfg(test)]
#[path = "blob_cov_tests.rs"]
mod cov_tests;

#[cfg(test)]
#[path = "blob_cov2_tests.rs"]
mod cov2_tests;
