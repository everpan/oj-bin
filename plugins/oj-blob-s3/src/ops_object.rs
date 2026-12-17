use super::rest;
use super::{BlobPluginState, PART_SIZE, PutStream, S3Cfg, blob_err, os_path, upload_url_envelope};
use object_store::aws::AmazonS3;
use object_store::signer::Signer;
use object_store::{ObjectStore, PutPayload};
use reqwest::Method;
use std::sync::Arc;
use std::sync::atomic::Ordering;

impl BlobPluginState {
    pub(crate) fn store(&self, handle: u64) -> Result<Arc<AmazonS3>, String> {
        self.stores
            .lock()
            .unwrap()
            .get(&handle)
            .map(|(s, _)| s.clone())
            .ok_or_else(|| format!("blob: unknown handle {handle}"))
    }

    pub(crate) fn cfg_of(&self, handle: u64) -> Result<S3Cfg, String> {
        self.stores
            .lock()
            .unwrap()
            .get(&handle)
            .map(|(_, c)| c.clone())
            .ok_or_else(|| format!("blob: unknown handle {handle}"))
    }

    pub(crate) async fn do_put(
        &self,
        handle: u64,
        key: &str,
        bytes: &[u8],
    ) -> Result<Vec<u8>, String> {
        let path = os_path(key)?;
        self.store(handle)?
            .put(&path, PutPayload::from(bytes.to_vec()))
            .await
            .map_err(|e| blob_err("put", e))?;
        Ok(b"".to_vec())
    }

    pub(crate) async fn do_get(&self, handle: u64, key: &str) -> Result<Vec<u8>, String> {
        let path = os_path(key)?;
        let r = self
            .store(handle)?
            .get(&path)
            .await
            .map_err(|e| blob_err("get", e))?;
        Ok(r.bytes().await.map_err(|e| blob_err("get", e))?.to_vec())
    }

    pub(crate) async fn do_del(&self, handle: u64, key: &str) -> Result<Vec<u8>, String> {
        let path = os_path(key)?;
        match self.store(handle)?.delete(&path).await {
            Ok(()) => {}
            Err(object_store::Error::NotFound { .. }) => {}
            Err(e) => return Err(format!("blob del: {e}")),
        }
        Ok(b"".to_vec())
    }

    pub(crate) async fn do_url(&self, handle: u64, key: &str) -> Result<Vec<u8>, String> {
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
    pub(crate) async fn do_upload_url(
        &self,
        handle: u64,
        key: &str,
        op: &str,
    ) -> Result<Vec<u8>, String> {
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

    pub(crate) async fn do_put_stream_open(
        &self,
        handle: u64,
        key: &str,
    ) -> Result<Vec<u8>, String> {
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

    pub(crate) async fn do_put_stream_chunk(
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

    pub(crate) async fn do_put_stream_finish(
        &self,
        handle: u64,
        upload_id: u64,
    ) -> Result<Vec<u8>, String> {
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
    pub(crate) async fn do_copy(
        &self,
        handle: u64,
        src: &str,
        dst: &str,
    ) -> Result<Vec<u8>, String> {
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
    pub(crate) async fn do_move(
        &self,
        handle: u64,
        src: &str,
        dst: &str,
    ) -> Result<Vec<u8>, String> {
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
    pub(crate) async fn do_read_range(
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

    pub(crate) async fn do_put_stream_abort(
        &self,
        handle: u64,
        upload_id: u64,
    ) -> Result<Vec<u8>, String> {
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
