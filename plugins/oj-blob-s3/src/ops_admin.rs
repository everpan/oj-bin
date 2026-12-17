use super::rest;
use super::{BlobPluginState, os_path, parse_http_date_ms, version_rows};

impl BlobPluginState {
    /// REQ-B 对象枚举。list-type=2 原生分页（continuation-token 透传为不透明 token 的
    /// 内载荷）；includeVersions → GET ?versions（key-marker+version-id-marker 双标记
    /// 以 JSON 串打包进同一 token 槽）。
    pub(crate) async fn do_list(&self, handle: u64, op: &str) -> Result<Vec<u8>, String> {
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
    pub(crate) async fn do_buckets(&self, handle: u64, _op: &str) -> Result<Vec<u8>, String> {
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
    pub(crate) async fn do_bucket_info(&self, handle: u64, op: &str) -> Result<Vec<u8>, String> {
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
    pub(crate) async fn do_metadata(
        &self,
        handle: u64,
        key: &str,
        _op: &str,
    ) -> Result<Vec<u8>, String> {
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
    pub(crate) async fn do_versions(
        &self,
        handle: u64,
        key: &str,
        _op: &str,
    ) -> Result<Vec<u8>, String> {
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
    pub(crate) async fn do_url_ex(
        &self,
        handle: u64,
        key: &str,
        op: &str,
    ) -> Result<Vec<u8>, String> {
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
