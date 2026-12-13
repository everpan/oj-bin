//! blob 轴 vtable（spec §3 保守形态；Task 4.2）。
//! 句柄语义同 es/db：connect 产 handle，close 释放；方法全返回 FfiFuture。
//! connect 透传注册名（spec §2：url 裁决——本版 s3 插件 url 对所有名字可用，保留签名）。
//! 无 serve 方法：core 下载路由的 serve = 经 FfiBlobBackend 组合（get+content_type 内联
//! 或 url 重定向），由适配器按后端语义实现（s3 → Redirect(url)）。

use crate::{FfiFuture, RBytes, RString};

#[stabby::stabby]
#[repr(C)]
pub struct BlobBackendVtable {
    /// 建立后端（name = 注册名，cfg = JSON 配置）。ok 值 = `{"handle": u64}` JSON。
    pub connect: extern "C" fn(name: RString, cfg: RString) -> FfiFuture,
    /// ok 值 = 空（成功）；content_type 空串 = 无显式 ct。
    pub put:
        extern "C" fn(handle: u64, key: RString, bytes: RBytes, content_type: RString) -> FfiFuture,
    /// ok 值 = 原始字节。
    pub get: extern "C" fn(handle: u64, key: RString) -> FfiFuture,
    /// 幂等删除；ok 值 = 空。
    pub del: extern "C" fn(handle: u64, key: RString) -> FfiFuture,
    /// ok 值 = URL 字符串字节（s3 presign / local 路由）。
    pub url: extern "C" fn(handle: u64, key: RString) -> FfiFuture,
    /// ABI 9 起：上传直传预签名。op = JSON：
    /// `{"kind":"put"}` / `{"kind":"multipart_initiate"}`（v0.1.147 实装：响应
    /// `{"uploadId":s}`）/ `{"kind":"multipart_part","upload_id":s,"part_number":n}`
    /// （响应 `{"url":s}`——partNumber/uploadId 参与签名的直传 PUT 预签名）/
    /// `{"kind":"multipart_list_parts","upload_id":s}`（响应 `{"parts":[{partNumber,size,etag}]}`，
    /// 断点续传数据源）/
    /// `{"kind":"multipart_complete","upload_id":s,"parts":[{"part_number":n,"etag":s}]}` /
    /// `{"kind":"multipart_abort","upload_id":s}`（幂等口径 = 该 uploadId 无未完成分片）。
    /// multipart 五态由插件服务器侧 REST 执行（除 part 预签名直传）。
    /// ok 值 = JSON（各 kind 见上）。不支持的上传形态返回 Err（宿主回落 handler 收字节）。
    pub upload_url: extern "C" fn(handle: u64, key: RString, op: RString) -> FfiFuture,
    /// ok 值 = content-type 字符串字节（无 → 空串）。
    pub content_type: extern "C" fn(handle: u64, key: RString) -> FfiFuture,
    pub close: extern "C" fn(handle: u64),
    /// ABI 10 起：流式上传——开会话。content_type 空串 = 无显式 ct。
    /// ok 值 = `{"upload_id":u64}`；不支持流式的后端返回 Err（宿主回落整体缓冲 put）。
    pub put_stream_open:
        extern "C" fn(handle: u64, key: RString, content_type: RString) -> FfiFuture,
    /// 追加一块字节（大小不限；s3 插件内部按 ≥5MiB 攒 part）。
    pub put_stream_chunk: extern "C" fn(handle: u64, upload_id: u64, bytes: RBytes) -> FfiFuture,
    /// 提交会话（local = 临时文件转正 + ct sidecar；s3 = complete multipart）。
    pub put_stream_finish: extern "C" fn(handle: u64, upload_id: u64) -> FfiFuture,
    /// 失败清理（**必加**：s3 abort multipart 防 orphan parts 烧钱；local 删临时文件）。
    pub put_stream_abort: extern "C" fn(handle: u64, upload_id: u64) -> FfiFuture,
    /// ABI 11 起：服务端复制（**src 保留**）。ok 值 = 空；src 不存在报错。
    /// 不支持服务端复制的后端返回 Err——宿主回落 `get` + `put`（字节进 V8，仅作能力保险）。
    pub copy: extern "C" fn(handle: u64, src: RString, dst: RString) -> FfiFuture,
    /// ABI 11 起：服务端搬移（**src 不再存在**；等价于 copy + del 的原子形态）。
    /// ok 值 = 空；src 不存在报错。不支持的后端返回 Err（宿主回落 copy + del）。
    pub move_to: extern "C" fn(handle: u64, src: RString, dst: RString) -> FfiFuture,
    /// ABI 11 起：区间读。**短读截断语义**——`offset + len` 越过对象尾部时返回实际可读到的
    /// 字节（可能短于 len），`offset` 已过尾部返回空字节。ok 值 = 读到的字节。
    /// 不支持区间读的后端返回 Err（宿主回落 `get` 全量再切片）。
    pub read_range: extern "C" fn(handle: u64, key: RString, offset: u64, len: u64) -> FfiFuture,
    // ---- ABI 14（v0.1.147）起：对象存储能力面（REQ-B/C/E，op JSON 模式——字段演进
    // 走 JSON 不再 bump ABI）。全部槽位对不支持的形态返回 Err（宿主透传结构化
    // not_supported；「Err = 未实现」是 blob 轴显式契约，见 docs/devkit/plugins/plugin-development.md）。
    // 错误类别前缀契约：blob:notfound:/blob:nobucket:/blob:auth:/blob:throttled:/blob:net:/
    // blob:not_supported:/blob:param:（宿主不猜字符串，分类在插件侧）。----
    /// 对象枚举（REQ-B）。op = `{prefix?,delimiter?,maxKeys?,token?,includeVersions?}`。
    /// ok 值 = JSON `{objects:[{key,size,lastModifiedMs,etag?,storageClass?,versionId?,
    /// isDeleteMarker?}], prefixes:[], nextContinuationToken?, isTruncated}`。
    /// token 不透明（base64 载荷内嵌 (tenant,name) 身份——宿主负责绑定，插件只透传校验）。
    pub list: extern "C" fn(handle: u64, op: RString) -> FfiFuture,
    /// 桶枚举（REQ-C）。op = `{}`（预留）。ok 值 = JSON `[{name,createdAtMs?}]`。
    pub buckets: extern "C" fn(handle: u64, op: RString) -> FfiFuture,
    /// 桶信息（REQ-C，尽力而为）。op = `{bucket}`。ok 值 = JSON
    /// `{versioning, encryption?, lifecycleRules?, errors?:[{field,code,message}]}`。
    pub bucket_info: extern "C" fn(handle: u64, op: RString) -> FfiFuture,
    /// 对象元数据（REQ-C）。op = `{}`（预留；userMetadata 键保留原样）。ok 值 = JSON
    /// `{contentType?,size,lastModifiedMs,etag?,versionId?,storageClass?,encryption?,
    /// checksums?,userMetadata:{},errors?:[...]}`。对象不存在 = Err(blob:notfound:)。
    pub metadata: extern "C" fn(handle: u64, key: RString, op: RString) -> FfiFuture,
    /// 对象版本列表（REQ-C）。ok 值 = JSON `[{versionId,isLatest,lastModifiedMs,size,
    /// isDeleteMarker?}]`；未开版本/不存在 = `[]`（REQ-C 验收 5 口径）。
    pub versions: extern "C" fn(handle: u64, key: RString, op: RString) -> FfiFuture,
    /// 带参预签名（REQ-E）。op = `{expiresIn?,disposition?,fileName?}`（缺省 900s）或
    /// `{"kind":"caps"}`（能力探测 → `{maxTtlSeconds,supportsDisposition,
    /// returnsUnauthenticatedLink}`；Err = 宿主回落默认）。ok 值 = JSON `{url}` / caps JSON。
    pub url_ex: extern "C" fn(handle: u64, key: RString, op: RString) -> FfiFuture,
}
