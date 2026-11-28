//! 签名 REST 面（REQ-B/C/E/F：object_store 不覆盖的 S3 API——multipart 四段、
//! buckets/versioning/versions、带 query 的预签名）。
//!
//! object_store 0.14 的 `Signer::signed_url` 只签 path（无 query 覆盖），带 query 的
//! SigV4 query-string-auth 是 `pub(crate)`——本模块手写（spec：
//! https://docs.aws.amazon.com/IAM/latest/UserGuide/create-signed-request.html）。
//! 服务器侧调用与客户端直传预签名共用 [`presign`]（query auth + UNSIGNED-PAYLOAD，
//! S3/MinIO 对 POST/GET/DELETE 全操作接受；reqwest 禁重定向——SSRF 注册期校验防 30x 绕过）。
//!
//! `shortcut:` 手写签名器未覆盖 header-auth 与 chunked streaming——上传走预签名 PUT
//! 直传，无需 chunked；后续若需要 header-auth（如 KMS 约束）再引 http crate 走
//! `AwsAuthorizer::try_authorize`。

use crate::S3Cfg;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

// 金样本测试注入的固定签名日期（生产无此分支）。**thread_local**：进程级静态会
// 污染并发跑的 env-gated 真机腿——签名日期被冻结 → MinIO "Request has expired"。
#[cfg(test)]
thread_local! {
    pub(crate) static FIXED_TEST_DATE: std::cell::RefCell<Option<(String, String)>> =
        const { std::cell::RefCell::new(None) };
}

/// UTC 时间的 SigV4 形（civil-from-days，Hinnant 算法；仓库不引 chrono）。
fn amz_dates() -> (String, String) {
    #[cfg(test)]
    if let Some(d) = FIXED_TEST_DATE.with(|c| c.borrow().clone()) {
        return d;
    }
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let short = format!("{y:04}{m:02}{d:02}");
    let long = format!(
        "{short}T{:02}{:02}{:02}Z",
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    );
    (short, long)
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// RFC3986 percent-encode（unreserved = A-Za-z0-9-._~；`encode_slash` 控制 `/`）。
fn uri_encode(s: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            b'/' if !encode_slash => out.push('/'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

fn hmac_hex(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("hmac key");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// 请求基 URL（path_style = endpoint/bucket/key；virtual = bucket.host/key；
/// endpoint 缺省 = AWS 虚拟风格）。返回（base_url, canonical_uri）。
fn base_url(cfg: &S3Cfg, key: &str) -> (String, String) {
    let bucket = cfg.bucket.as_deref().unwrap_or_default();
    let enc_key = uri_encode(key, false);
    match cfg.endpoint.as_deref().filter(|s| !s.is_empty()) {
        Some(ep) => {
            let ep = ep.trim_end_matches('/');
            if cfg.path_style {
                (
                    format!("{ep}/{bucket}/{enc_key}"),
                    format!("/{bucket}/{enc_key}"),
                )
            } else {
                // http(s)://host[:port] → bucket.host[:port]
                let (scheme, host) = ep.split_once("://").unwrap_or(("https", ep));
                (
                    format!("{scheme}://{bucket}.{host}/{enc_key}"),
                    format!("/{enc_key}"),
                )
            }
        }
        None => {
            let region = cfg_region(cfg);
            (
                format!("https://{bucket}.s3.{region}.amazonaws.com/{enc_key}"),
                format!("/{enc_key}"),
            )
        }
    }
}

fn cfg_region(cfg: &S3Cfg) -> &str {
    cfg.region
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("us-east-1")
}

/// SigV4 query-string-auth 预签名（UNSIGNED-PAYLOAD；extra_query 参与签名——
/// partNumber/uploadId/list 参数等）。返回可直接交给客户端/reqwest 的完整 URL。
pub fn presign(
    cfg: &S3Cfg,
    method: &str,
    key: &str,
    extra_query: &[(String, String)],
    expires_secs: u64,
) -> Result<String, String> {
    let (base, canonical_uri) = base_url(cfg, key);
    presign_with(
        cfg,
        method,
        &base,
        &canonical_uri,
        extra_query,
        expires_secs,
    )
}

/// service 根（GET Service，ListAllMyBuckets）：canonical uri = "/"，URL 无 bucket 前缀。
pub fn presign_service(cfg: &S3Cfg, method: &str) -> Result<String, String> {
    let ep = cfg.endpoint.as_deref().filter(|s| !s.is_empty());
    let base = match ep {
        Some(ep) => ep.trim_end_matches('/').to_string(),
        None => format!("https://s3.{}.amazonaws.com", cfg_region(cfg)),
    };
    presign_with(cfg, method, &base, "/", &[], 60)
}

fn presign_with(
    cfg: &S3Cfg,
    method: &str,
    base: &str,
    canonical_uri: &str,
    extra_query: &[(String, String)],
    expires_secs: u64,
) -> Result<String, String> {
    let secret = cfg
        .secret_key
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "blob s3: secret_key required for signing".to_string())?;
    let key_id = cfg
        .access_key
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "blob s3: access_key required for signing".to_string())?;
    let region = cfg_region(cfg);
    let (short_date, long_date) = amz_dates();
    let scope = format!("{short_date}/{region}/s3/aws4_request");

    let mut query: Vec<(String, String)> = extra_query.to_vec();
    query.push(("X-Amz-Algorithm".into(), "AWS4-HMAC-SHA256".into()));
    query.push(("X-Amz-Credential".into(), format!("{key_id}/{scope}")));
    query.push(("X-Amz-Date".into(), long_date.clone()));
    query.push(("X-Amz-Expires".into(), expires_secs.to_string()));
    query.push(("X-Amz-SignedHeaders".into(), "host".into()));
    if let Some(tok) = cfg.session_token.as_deref().filter(|s| !s.is_empty()) {
        query.push(("X-Amz-Security-Token".into(), tok.to_string()));
    }
    // 规范查询串：按键名字典序，同键按值；值严格编码。
    query.sort();
    let canonical_query = query
        .iter()
        .map(|(k, v)| format!("{}={}", uri_encode(k, true), uri_encode(v, true)))
        .collect::<Vec<_>>()
        .join("&");

    // host 从 base URL 取（含 port；virtual 风格已带 bucket 前缀）。
    let host = base
        .split_once("://")
        .map(|(_, r)| r)
        .unwrap_or(base)
        .split(['/', '?'])
        .next()
        .unwrap_or_default()
        .to_string();
    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_query}\nhost:{host}\n\nhost\nUNSIGNED-PAYLOAD"
    );
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{long_date}\n{scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );
    let k_date = hmac_hex(format!("AWS4{secret}").as_bytes(), short_date.as_bytes());
    let k_region = hmac_hex(&k_date, region.as_bytes());
    let k_service = hmac_hex(&k_region, b"s3");
    let k_signing = hmac_hex(&k_service, b"aws4_request");
    let signature = hex(&hmac_hex(&k_signing, string_to_sign.as_bytes()));
    Ok(format!(
        "{base}?{canonical_query}&X-Amz-Signature={signature}"
    ))
}

/// 服务器侧签名调用（query auth + reqwest 禁重定向）。返回 (status, body)。
pub async fn call(
    cfg: &S3Cfg,
    client: &reqwest::Client,
    method: &str,
    key: &str,
    extra_query: &[(String, String)],
    body: Option<&[u8]>,
) -> Result<(u16, Vec<u8>), String> {
    let url = presign(cfg, method, key, extra_query, 60)?;
    let m = reqwest::Method::from_bytes(method.as_bytes())
        .map_err(|e| format!("blob s3 rest: bad method '{method}': {e}"))?;
    let mut req = client.request(m, &url);
    if let Some(b) = body {
        req = req.body(b.to_vec());
    }
    let resp = req.send().await.map_err(|e| format!("blob s3 rest: {e}"))?;
    let status = resp.status().as_u16();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("blob s3 rest body: {e}"))?;
    Ok((status, bytes.to_vec()))
}

/// service 根调用（GET Service，ListAllMyBuckets；canonical "/"）。
pub async fn call_service(cfg: &S3Cfg, client: &reqwest::Client) -> Result<(u16, Vec<u8>), String> {
    let url = presign_service(cfg, "GET")?;
    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("blob s3 rest: {e}"))?;
    let status = resp.status().as_u16();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("blob s3 rest body: {e}"))?;
    Ok((status, bytes.to_vec()))
}

/// 签名 REST 客户端（禁重定向——注册期 SSRF 校验防 30x 跳内网绕过）。
pub fn client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
}

// ---- XML 最小提取（R7 裁决：字符串提取 + 金样本单元锁定）----

/// 首个 `<tag>…</tag>` 的内文（剥空白；XML 实体仅处理 S3 常见的 &amp; &lt; &gt; &quot;
/// &apos; 与数字引用——UploadId/ETag/键名实际只可能出现前三种）。
pub fn xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(unescape(xml[start..end].trim()))
}

/// 重复元素的逐项提取（键内文对；`<Version>` / `<DeleteMarker>` 兄弟元素按出现顺序
/// 配对——金样本锁死，不全局搜第一个 ETag）。
pub fn xml_entries(xml: &str, entry: &str, fields: &[&str]) -> Vec<Vec<Option<String>>> {
    let mut rows = Vec::new();
    let open = format!("<{entry}>");
    let close = format!("</{entry}>");
    let mut rest = xml;
    while let Some(s) = rest.find(&open) {
        let body_start = s + open.len();
        let Some(rel_end) = rest[body_start..].find(&close) else {
            break;
        };
        let body = &rest[body_start..body_start + rel_end];
        rows.push(fields.iter().map(|f| xml_tag(body, f)).collect());
        rest = &rest[body_start + rel_end + close.len()..];
    }
    rows
}

/// S3 ISO8601（`2026-11-28T12:34:56.000Z`，毫秒可缺）→ epoch ms。解析失败 = 0
/// （调用方不编造，列表排序仍稳定）。
pub fn iso8601_to_ms(s: &str) -> u64 {
    let b = s.as_bytes();
    if b.len() < 19 {
        return 0;
    }
    let num = |r: std::ops::Range<usize>| s.get(r).and_then(|x| x.parse::<i64>().ok());
    let (Some(y), Some(mo), Some(d), Some(h), Some(mi), Some(se)) = (
        num(0..4),
        num(5..7),
        num(8..10),
        num(11..13),
        num(14..16),
        num(17..19),
    ) else {
        return 0;
    };
    // days_from_civil（Hinnant；与 amz_dates 的 civil_from_days 互逆）。
    let yy = if mo <= 2 { y - 1 } else { y };
    let era = if yy >= 0 { yy } else { yy - 399 } / 400;
    let yoe = yy - era * 400;
    let mp = if mo > 2 { mo - 3 } else { mo + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let millis_ms = s
        .get(20..23)
        .and_then(|x| x.parse::<u64>().ok())
        .unwrap_or(0);
    ((days * 86_400 + h * 3600 + mi * 60 + se) as u64) * 1000 + millis_ms
}

/// RFC 6266 Content-Disposition 值（filename ASCII 回退 + filename* UTF-8）。
pub fn content_disposition(disposition: &str, file_name: &str) -> String {
    let ascii: String = file_name
        .chars()
        .map(|c| {
            if c.is_ascii() && c != '"' && c != '\\' && c != '%' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!(
        "{disposition}; filename=\"{ascii}\"; filename*=UTF-8''{}",
        uri_encode(file_name, true)
    )
}

/// `<Error><Code>…` 提取（错误分类的机器可读来源）。
pub fn xml_error_code(xml: &str) -> Option<String> {
    xml_tag(xml, "Code")
}

fn unescape(s: &str) -> String {
    let mut out = s.to_string();
    for (pat, rep) in [
        ("&amp;", "&"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&apos;", "'"),
    ] {
        out = out.replace(pat, rep);
    }
    // 数字实体（&#NN; / &#xHH;）——S3 元数据键值可含；逐个替换。
    while let Some(i) = out.find("&#") {
        let Some(semi) = out[i..].find(';') else {
            break;
        };
        let ent = &out[i + 2..i + semi];
        let ch = if let Some(h) = ent.strip_prefix('x').or_else(|| ent.strip_prefix('X')) {
            u32::from_str_radix(h, 16).ok()
        } else {
            ent.parse::<u32>().ok()
        }
        .and_then(char::from_u32);
        match ch {
            Some(c) => out.replace_range(i..i + semi + 1, &c.to_string()),
            None => break, // 非法实体停止（防御：不吞全文）
        }
    }
    out
}

/// 状态码 + `<Error><Code>` → 类别前缀（blob_err 同族契约；服务器侧 REST 的分类出口）。
pub fn classify_rest(op: &str, status: u16, body: &[u8]) -> String {
    let code = std::str::from_utf8(body).ok().and_then(xml_error_code);
    let code = code.as_deref().unwrap_or("");
    let cat = match (status, code) {
        (404, "NoSuchUpload") | (404, "NoSuchKey") => "blob:notfound:",
        (404, "NoSuchBucket") => "blob:nobucket:",
        (401, _) | (403, _) => "blob:auth:",
        (s, _) if s >= 500 || code == "SlowDown" => "blob:throttled:",
        _ => "blob:net:",
    };
    let detail = String::from_utf8_lossy(&body[..body.len().min(200)]);
    format!(
        "{cat} {op}: status {status} {}",
        crate::scrub(detail.trim())
    )
}

/// 已初始化的 reqwest 客户端（插件级单例，懒建）。
pub fn shared_client() -> &'static reqwest::Client {
    use std::sync::OnceLock;
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| client().expect("blob s3 rest client"))
}

// ---- 金样本单测（R7 裁决：字符串提取的脆性由此锁定；签名器由独立 python 实现的
// SigV4 向量交叉验证——本向量与 aws4 签名规范逐字段一致，MinIO 真腿再验运行时面）----

#[cfg(test)]
mod golden {
    use super::*;
    use crate::scrub;

    fn cfg() -> S3Cfg {
        serde_json::from_value(serde_json::json!({
            "endpoint": "http://127.0.0.1:9000",
            "bucket": "oj-test",
            "region": "us-east-1",
            "access_key": "minioadmin",
            "secret_key": "minioadmin",
            "path_style": true,
        }))
        .unwrap()
    }

    /// SigV4 query auth 金样本（独立 python 实现交叉计算）。
    /// GET /oj-test/a b/c.txt?list-type=2，20261128T000000Z，expires 60。
    #[test]
    fn presign_matches_independent_vector() {
        FIXED_TEST_DATE
            .with(|c| *c.borrow_mut() = Some(("20261128".into(), "20261128T000000Z".into())));
        let url = presign(
            &cfg(),
            "GET",
            "a b/c.txt",
            &[("list-type".into(), "2".into())],
            60,
        )
        .unwrap();
        assert!(
            url.starts_with("http://127.0.0.1:9000/oj-test/a%20b/c.txt?"),
            "{url}"
        );
        assert!(
            url.contains("X-Amz-Credential=minioadmin%2F20261128%2Fus-east-1%2Fs3%2Faws4_request"),
            "credential must be strictly encoded: {url}"
        );
        assert!(
            url.contains(
                "X-Amz-Signature=702abf4af61a26bf553b057a19f2b4134b3b134e9ab90907c35dae7c3d8817ec"
            ),
            "signature mismatch: {url}"
        );
    }

    /// XML 提取金样本：ListObjectsV2（Contents/CommonPrefixes/截断标记）。
    #[test]
    fn xml_list_v2_golden() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
<Name>oj-test</Name><Prefix></Prefix><Delimiter>/</Delimiter>
<IsTruncated>true</IsTruncated>
<NextContinuationToken>1ueGcxLPRx1Tr/XYExNHnhwYsJE==</NextContinuationToken>
<Contents><Key>docs/000.txt</Key><Size>10</Size><LastModified>2026-11-28T12:34:56.789Z</LastModified><ETag>"abc123"</ETag><StorageClass>STANDARD</StorageClass></Contents>
<Contents><Key>docs/001.txt</Key><Size>20</Size><LastModified>2026-11-28T01:02:03Z</LastModified><ETag>"def456"</ETag></Contents>
<CommonPrefixes><Prefix>docs/sub/</Prefix></CommonPrefixes>
</ListBucketResult>"#;
        let rows = xml_entries(
            xml,
            "Contents",
            &["Key", "Size", "LastModified", "ETag", "StorageClass"],
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0].as_deref(), Some("docs/000.txt"));
        assert_eq!(rows[0][1].as_deref(), Some("10"));
        assert_eq!(
            iso8601_to_ms(rows[0][2].as_deref().unwrap()),
            1_795_869_296_789
        );
        assert_eq!(rows[0][3].as_deref(), Some("\"abc123\""));
        assert_eq!(rows[1][4].as_deref(), None); // StorageClass 缺席
        let prefixes = xml_entries(xml, "CommonPrefixes", &["Prefix"]);
        assert_eq!(prefixes[0][0].as_deref(), Some("docs/sub/"));
        assert_eq!(xml_tag(xml, "IsTruncated").as_deref(), Some("true"));
        assert_eq!(
            xml_tag(xml, "NextContinuationToken").as_deref(),
            Some("1ueGcxLPRx1Tr/XYExNHnhwYsJE==")
        );
    }

    /// ListVersionsResult 金样本：`<Version>` 与 `<DeleteMarker>` 兄弟元素按出现顺序
    /// 配对提取（评审硬规则——不能全局搜第一个 ETag）。
    #[test]
    fn xml_versions_golden() {
        let xml = r#"<ListVersionsResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
<Name>oj-test-ver</Name><Prefix>docs/a.txt</Prefix><IsTruncated>false</IsTruncated>
<Version><Key>docs/a.txt</Key><VersionId>v2</VersionId><IsLatest>true</IsLatest><LastModified>2026-11-28T03:00:00.000Z</LastModified><Size>7</Size><ETag>"e2"</ETag></Version>
<DeleteMarker><Key>docs/a.txt</Key><VersionId>v1m</VersionId><IsLatest>false</IsLatest><LastModified>2026-11-28T02:00:00.000Z</LastModified></DeleteMarker>
<Version><Key>docs/a.txt</Key><VersionId>v0</VersionId><IsLatest>false</IsLatest><LastModified>2026-11-28T01:00:00.000Z</LastModified><Size>5</Size><ETag>"e0"</ETag></Version>
</ListVersionsResult>"#;
        let vers = xml_entries(
            xml,
            "Version",
            &[
                "Key",
                "VersionId",
                "IsLatest",
                "LastModified",
                "Size",
                "ETag",
            ],
        );
        let markers = xml_entries(
            xml,
            "DeleteMarker",
            &["Key", "VersionId", "IsLatest", "LastModified"],
        );
        assert_eq!(vers.len(), 2);
        assert_eq!(vers[0][1].as_deref(), Some("v2"));
        assert_eq!(vers[1][4].as_deref(), Some("5"));
        assert_eq!(markers.len(), 1);
        assert_eq!(markers[0][1].as_deref(), Some("v1m"));
        // iso8601（含毫秒）。
        assert_eq!(iso8601_to_ms("2026-11-28T03:00:00.000Z"), 1_795_834_800_000);
    }

    /// complete 的 200 + `<Error>` body 文档化形态（工程评审缺陷 2 的硬规则）。
    #[test]
    fn complete_error_body_is_detectable() {
        let ok_body = r#"<CompleteMultipartUploadResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Location>http://x/oj-test/k</Location><Bucket>oj-test</Bucket><Key>k</Key><ETag>"sum-etag"</ETag></CompleteMultipartUploadResult>"#;
        assert!(xml_error_code(ok_body).is_none());
        assert!(xml_tag(ok_body, "ETag").is_some());
        let err_body = r#"<Error><Code>InternalError</Code><Message>We encountered an internal error. Please try again.</Message></Error>"#;
        assert_eq!(xml_error_code(err_body).as_deref(), Some("InternalError"));
        assert!(xml_tag(err_body, "ETag").is_none());
        // classify_rest 状态码分类表。
        assert!(
            classify_rest("c", 404, b"<Error><Code>NoSuchUpload</Code></Error>")
                .starts_with("blob:notfound:")
        );
        assert!(
            classify_rest("c", 404, b"<Error><Code>NoSuchBucket</Code></Error>")
                .starts_with("blob:nobucket:")
        );
        assert!(
            classify_rest("c", 403, b"<Error><Code>AccessDenied</Code></Error>")
                .starts_with("blob:auth:")
        );
        assert!(
            classify_rest("c", 503, b"<Error><Code>SlowDown</Code></Error>")
                .starts_with("blob:throttled:")
        );
    }

    /// RFC 6266 disposition（E2：中文文件名 → filename* UTF-8）。
    #[test]
    fn content_disposition_golden() {
        let d = content_disposition("attachment", "报告.pdf");
        assert!(d.starts_with("attachment;"));
        assert!(d.contains("filename*=UTF-8''%E6%8A%A5%E5%91%8A.pdf"), "{d}");
        assert!(d.contains("filename=\"__.pdf\""), "{d}");
        let d2 = content_disposition("inline", "plain.txt");
        assert!(d2.contains("filename=\"plain.txt\""));
    }

    /// scrub：URL query（uploadId/签名）不进错误文本。
    #[test]
    fn scrub_strips_query() {
        assert_eq!(
            scrub("GET http://h/b?uploadId=abc&X-Amz-Signature=z failed"),
            "GET http://h/b? failed"
        );
    }

    /// ISO8601 边界：无毫秒 / 非法输入。
    #[test]
    fn iso8601_edges() {
        assert_eq!(iso8601_to_ms("2026-11-28T01:02:03Z"), 1_795_827_723_000);
        assert_eq!(iso8601_to_ms("garbage"), 0);
        assert_eq!(iso8601_to_ms(""), 0);
    }
}
