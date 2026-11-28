//! blob 元数据面（REQ-B/C/E，ABI 14；方案 docs/upstream-blob-capability-plan.md §3.4-3.6）。
//!
//! - 分页 token：不透明 base64，载荷内嵌 (tenant, name) 身份（跨后端 token = 参数错误，
//!   堵 s3←s3 跨桶串读）；无 TTL（弱一致契约）。local 游标 = (kind,key)；s3 = 原生
//!   continuation-token 包裹（完整性 = 结构校验 + S3 侧拒绝兜底，无伪造承诺）。
//! - 参数校验在 host op 层（E3 四非法值 / maxKeys / bucket opt 拒绝 → L1-local 可测）。
//! - op 全部走 blob_dynamic 的 R11 信封。
//!
//! local 后端的枚举（[`walk_local`]）：层级字典序——每层子项按 sort_key（目录名后补
//! `/`）排序，目录先出 prefix 条目再递归内容；顺序确定性由本模块定义（与 S3 的纯字节序
//! 交错不同，翻页稳定性契约一致）。`.ct`/`.filename` 仅当同目录存在 base 文件才视为
//! sidecar 跳过（防误删 `cert.ct` 真实对象）；`.oj-tmp-upload-*` 残骸一律过滤。

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use base64::Engine;
use deno_core::{OpState, op2};
use deno_error::JsErrorBox;

use super::ReqState;
use super::blob_dynamic::{envelope_err, prefixed_err_envelope};

pub const MAX_KEYS: u64 = 1000;

/// list 入参（op 层解析校验后的规范形态；token 已由 op 层解码为 [`Cursor`]）。
#[derive(Debug, Clone)]
pub struct ListOpts {
    pub prefix: String,
    pub delimiter: String,
    pub max_keys: u64,
    pub cursor: Option<Cursor>,
    pub include_versions: bool,
}

/// 后端返回的**原始**下一页游标（身份绑定由 op 层签——后端不知 tenant/name）。
#[derive(Debug, Clone)]
pub enum RawNext {
    Local { after: (char, String) },
    S3 { token: String },
}

impl RawNext {
    fn to_cursor(&self) -> Cursor {
        match self {
            RawNext::Local { after } => Cursor::Local {
                after: Some(after.clone()),
            },
            RawNext::S3 { token } => Cursor::S3 {
                token: token.clone(),
            },
        }
    }
}

/// 枚举页（后端契约形状）。
pub struct ListPage {
    pub objects: Vec<serde_json::Value>,
    pub prefixes: Vec<String>,
    pub raw_next: Option<RawNext>,
    pub is_truncated: bool,
}

/// 分页游标（token 解码产物）。Local = (kind, key)；S3 = 原生 token。
#[derive(Debug, Clone)]
pub enum Cursor {
    /// kind 'o' = object / 'p' = prefix（层级序内可比较的确定性游标）。
    Local {
        after: Option<(char, String)>,
    },
    S3 {
        token: String,
    },
}

pub fn encode_token(tenant: Option<&str>, name: &str, cur: &Cursor) -> String {
    let payload = match cur {
        Cursor::Local { after } => serde_json::json!({
            "v": 1, "tenant": tenant.unwrap_or(""), "name": name,
            "after": after.as_ref().map(|(k, key)| serde_json::json!({"kind": k.to_string(), "key": key})),
        }),
        Cursor::S3 { token } => serde_json::json!({
            "v": 1, "tenant": tenant.unwrap_or(""), "name": name, "s3": token,
        }),
    };
    base64::engine::general_purpose::STANDARD.encode(payload.to_string())
}

/// Err = 参数错误文案（token 篡改/非法/跨后端一律参数错误，不静默空页）。
pub fn decode_token(tenant: Option<&str>, name: &str, raw: &str) -> Result<Cursor, String> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(raw)
        .map_err(|_| "blob.list: continuationToken is invalid (not base64)".to_string())?;
    let v: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|_| "blob.list: continuationToken is invalid (bad JSON)".to_string())?;
    let tok_tenant = v["tenant"].as_str().unwrap_or("");
    let tok_name = v["name"].as_str().unwrap_or("");
    if tok_tenant != tenant.unwrap_or("") || tok_name != name {
        return Err(
            "blob.list: continuationToken does not belong to this backend/tenant".to_string(),
        );
    }
    if let Some(s3) = v["s3"].as_str() {
        return Ok(Cursor::S3 {
            token: s3.to_string(),
        });
    }
    match v.get("after") {
        None | Some(serde_json::Value::Null) => Ok(Cursor::Local { after: None }),
        Some(a) => {
            let kind = a["kind"].as_str().unwrap_or("");
            let key = a["key"].as_str().unwrap_or_default();
            if key.is_empty() || (kind != "o" && kind != "p") {
                return Err("blob.list: continuationToken is invalid (bad cursor)".to_string());
            }
            Ok(Cursor::Local {
                after: Some((kind.chars().next().unwrap_or('o'), key.to_string())),
            })
        }
    }
}

impl ListOpts {
    /// 解析 + host 层校验（token 除外——身份绑定在 op_blob_list 一并做）。
    /// `bucket` opt 不接受（显式参数错误——现架构一后端=一桶）。
    pub fn parse(v: &serde_json::Value) -> Result<Self, String> {
        if !v["bucket"].is_null() {
            return Err(
                "blob.list: 'bucket' is not supported (one backend = one bucket)".to_string(),
            );
        }
        let max_keys = match v.get("maxKeys") {
            None | Some(serde_json::Value::Null) => MAX_KEYS,
            Some(x) => {
                let n = x
                    .as_f64()
                    .ok_or_else(|| "blob.list: maxKeys must be an integer".to_string())?;
                if n.fract() != 0.0 {
                    return Err("blob.list: maxKeys must be an integer".to_string());
                }
                let n = n as u64;
                if n == 0 || n > MAX_KEYS {
                    return Err(format!("blob.list: maxKeys must be 1..={MAX_KEYS}"));
                }
                n
            }
        };
        Ok(Self {
            prefix: v["prefix"].as_str().unwrap_or("").to_string(),
            delimiter: v["delimiter"].as_str().unwrap_or("").to_string(),
            max_keys,
            cursor: None,
            include_versions: v["includeVersions"].as_bool().unwrap_or(false),
        })
    }
}

// ---- local 目录游走（LocalBlob::list 的实现内核）----

/// 一条枚举项（kind 'o' 对象 / 'p' 前缀）。
pub struct LocalEntry {
    pub kind: char,
    pub key: String,
    pub size: u64,
    pub mtime_ms: u64,
}

fn sidecar_filtered(dir: &Path, name: &str) -> bool {
    if name.starts_with(".oj-tmp-upload-") {
        return true;
    }
    for suf in [".ct", ".filename"] {
        if let Some(base) = name.strip_suffix(suf)
            && !base.is_empty()
            && dir.join(base).exists()
        {
            return true;
        }
    }
    false
}

fn ms_now_of(m: std::fs::Metadata) -> u64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 游标/预算过滤（emit 即收；预算耗尽返回 false = 截断信号）。
fn emit_entry(
    out: &mut Vec<LocalEntry>,
    prefixes: &mut Vec<String>,
    budget: &mut usize,
    after: &Option<(char, String)>,
    e: LocalEntry,
) -> bool {
    // 游标过滤：(key,kind) 严格大于 after 才收（同序确定性）。
    if let Some((ak, akey)) = after {
        let ord = e.key.as_str().cmp(akey.as_str());
        if ord == std::cmp::Ordering::Less || (ord == std::cmp::Ordering::Equal && e.kind <= *ak) {
            return true; // 跳过（不计预算）
        }
    }
    if *budget == 0 {
        return false;
    }
    if e.kind == 'o' {
        out.push(e);
    } else {
        prefixes.push(e.key);
    }
    *budget -= 1;
    true
}

/// 游走产出（截断到 max 即停）。`is_truncated` = 产出数达 max 且仍有后续。
/// 顺序 = 层级字典序（sort_key 排序，先条目后子目录内容）。
pub fn walk_local(
    root: &Path,
    opts: &ListOpts,
    after: Option<(char, String)>,
) -> std::io::Result<(Vec<LocalEntry>, Vec<String>, bool)> {
    #[allow(clippy::too_many_arguments)] // 游走递归的显式状态（比 struct 更直白）
    fn walk_dir(
        dir: &std::path::Path,
        rel: &str,
        byte_prefix: &str,
        fold: bool,
        after: &Option<(char, String)>,
        out: &mut Vec<LocalEntry>,
        prefixes: &mut Vec<String>,
        budget: &mut usize,
        truncated: &mut bool,
    ) -> bool {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return true;
        };
        let mut children: Vec<(String, std::path::PathBuf, bool)> = Vec::new();
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            if sidecar_filtered(dir, &name) {
                continue;
            }
            let is_dir = ent.path().is_dir();
            let sort_key = if is_dir {
                format!("{name}/")
            } else {
                name.clone()
            };
            children.push((sort_key, ent.path(), is_dir));
        }
        children.sort_by(|a, b| a.0.cmp(&b.0)); // UTF-8 字节序
        for (sort_key, path, is_dir) in children {
            let key = format!("{rel}{sort_key}");
            if !byte_prefix.is_empty() && !key.starts_with(byte_prefix) {
                continue;
            }
            let e = if is_dir {
                LocalEntry {
                    kind: 'p',
                    key: key.clone(),
                    size: 0,
                    mtime_ms: 0,
                }
            } else {
                let Ok(md) = std::fs::metadata(&path) else {
                    continue;
                };
                LocalEntry {
                    kind: 'o',
                    key: key.clone(),
                    size: md.len(),
                    mtime_ms: ms_now_of(md),
                }
            };
            if is_dir {
                if fold {
                    // delimiter 折叠：目录只出 prefix 条目，不深入。
                    if !emit_entry(out, prefixes, budget, after, e) {
                        *truncated = true;
                        return false;
                    }
                } else if !walk_dir(
                    &path,
                    &format!("{rel}{sort_key}"),
                    "",
                    fold,
                    after,
                    out,
                    prefixes,
                    budget,
                    truncated,
                ) {
                    return false;
                }
            } else if !emit_entry(out, prefixes, budget, after, e) {
                *truncated = true;
                return false;
            }
        }
        true
    }

    let mut out: Vec<LocalEntry> = Vec::new();
    let mut prefixes: Vec<String> = Vec::new();
    let fold = !opts.delimiter.is_empty();
    // prefix 定位：最深已存在的目录段为起点；剩余段作为字节前缀过滤。
    let mut start = root.to_path_buf();
    let mut rel = String::new();
    for seg in opts.prefix.split('/') {
        if seg.is_empty() {
            break; // 尾 `/` 或双斜杠：段结束
        }
        // 防穿越：`.`/`..` 段拒绝下降（local key 本就不允许这两类段——valid_key；
        // 不拦则 join("..") 会越出 blob root 列宿主目录）。
        if seg == "." || seg == ".." {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "blob.list: prefix '{}' contains a '.' or '..' segment",
                    opts.prefix
                ),
            ));
        }
        let next = start.join(seg);
        if next.is_dir() {
            start = next;
            rel.push_str(seg);
            rel.push('/');
        } else {
            break; // 文件或不存在：剩余 prefix 由 starts_with 过滤
        }
    }
    // prefix 未落在目录边界（如 "a/b/c.txt"）→ 字面量过滤。
    let byte_prefix = if rel.len() < opts.prefix.len() {
        opts.prefix.clone()
    } else {
        String::new()
    };
    let mut truncated = false;
    let mut budget = opts.max_keys as usize;
    walk_dir(
        &start,
        &rel,
        &byte_prefix,
        fold,
        &after,
        &mut out,
        &mut prefixes,
        &mut budget,
        &mut truncated,
    );
    Ok((out, prefixes, truncated))
}

// ---- op 层（R11 信封；参数校验在本层，进 L1-local）----

/// `{"ok":true}` 与契约 JSON 的合流（契约字段平铺到顶层）。
fn ok_with(mut fields: serde_json::Value) -> String {
    if let serde_json::Value::Object(map) = &mut fields {
        map.insert("ok".into(), serde_json::Value::Bool(true));
    }
    fields.to_string()
}

/// blob.list(opts?) → `{ok, objects, prefixes, nextContinuationToken?, isTruncated}`。
#[op2]
#[string]
pub async fn op_blob_list(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
    #[string] opts: Option<String>,
) -> Result<String, JsErrorBox> {
    let tenant = state.borrow().borrow::<ReqState>().req.tenant_id.clone();
    let opts_v: serde_json::Value = match opts.as_deref() {
        Some("") | None => serde_json::json!({}),
        Some(s) => serde_json::from_str(s)
            .map_err(|e| JsErrorBox::generic(format!("blob.list: bad opts JSON: {e}")))?,
    };
    let opts = match ListOpts::parse(&opts_v) {
        Ok(mut o) => {
            o.cursor = match opts_v
                .get("token")
                .or_else(|| opts_v.get("continuationToken"))
            {
                None | Some(serde_json::Value::Null) => None,
                Some(t) => match decode_token(tenant.as_deref(), &name, t.as_str().unwrap_or("")) {
                    Ok(c) => Some(c),
                    Err(m) => return Ok(envelope_err("param", m)),
                },
            };
            o
        }
        Err(m) => return Ok(envelope_err("param", m)),
    };
    let b = super::blob::backend_named(&state.borrow(), &name)?;
    match b.list(&opts).await {
        Ok(page) => {
            let mut env = serde_json::json!({
                "ok": true,
                "objects": page.objects,
                "prefixes": page.prefixes,
                "isTruncated": page.is_truncated,
            });
            if let (true, Some(raw)) = (page.is_truncated, page.raw_next) {
                env["nextContinuationToken"] = serde_json::Value::String(encode_token(
                    tenant.as_deref(),
                    &name,
                    &raw.to_cursor(),
                ));
            }
            Ok(env.to_string())
        }
        Err(e) => Ok(prefixed_err_envelope(e.to_string())),
    }
}

/// blob.buckets(name?) → `{ok, buckets:[{name, createdAtMs?}]}`。
#[op2]
#[string]
pub async fn op_blob_buckets(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
) -> Result<String, JsErrorBox> {
    let b = super::blob::backend_named(&state.borrow(), &name)?;
    match b.buckets().await {
        Ok(v) => Ok(ok_with(v)),
        Err(e) => Ok(prefixed_err_envelope(e.to_string())),
    }
}

/// blob.bucketInfo(bucket, name?) → `{ok, versioning, ...}`（尽力而为 + errors）。
#[op2]
#[string]
pub async fn op_blob_bucket_info(
    state: Rc<RefCell<OpState>>,
    #[string] bucket: String,
    #[string] name: String,
) -> Result<String, JsErrorBox> {
    if bucket.is_empty() {
        return Ok(envelope_err(
            "param",
            "blob.bucketInfo: bucket is required".into(),
        ));
    }
    let b = super::blob::backend_named(&state.borrow(), &name)?;
    match b.bucket_info(&bucket).await {
        Ok(v) => Ok(ok_with(v)),
        Err(e) => Ok(prefixed_err_envelope(e.to_string())),
    }
}

/// blob.metadata(key, name?) → `{ok, ...元数据}`（对象不存在 = not_found）。
#[op2]
#[string]
pub async fn op_blob_metadata(
    state: Rc<RefCell<OpState>>,
    #[string] key: String,
    #[string] name: String,
) -> Result<String, JsErrorBox> {
    if !super::blob::valid_key(&key) {
        return Ok(envelope_err("param", format!("invalid blob key '{key}'")));
    }
    let b = super::blob::backend_named(&state.borrow(), &name)?;
    match b.metadata(&key).await {
        Ok(v) => Ok(ok_with(v)),
        Err(e) => Ok(prefixed_err_envelope(e.to_string())),
    }
}

/// blob.versions(key, name?) → `{ok, versions:[...]}`（未开版本/不存在 = `[]`）。
#[op2]
#[string]
pub async fn op_blob_versions(
    state: Rc<RefCell<OpState>>,
    #[string] key: String,
    #[string] name: String,
) -> Result<String, JsErrorBox> {
    if !super::blob::valid_key(&key) {
        return Ok(envelope_err("param", format!("invalid blob key '{key}'")));
    }
    let b = super::blob::backend_named(&state.borrow(), &name)?;
    match b.versions(&key).await {
        Ok(v) => Ok(ok_with(v)),
        Err(e) => Ok(prefixed_err_envelope(e.to_string())),
    }
}

/// url_ex 参数校验（REQ-E §3.2：整数 60..=604800，不钳制；disposition 白名单）。
fn validate_url_ex(v: &serde_json::Value) -> Result<(), String> {
    if let Some(x) = v.get("expiresIn").filter(|x| !x.is_null()) {
        let n = x
            .as_f64()
            .ok_or_else(|| "blob.url: expiresIn must be an integer (seconds)".to_string())?;
        if n.fract() != 0.0 {
            return Err("blob.url: expiresIn must be an integer (seconds)".to_string());
        }
        if !(60.0..=604_800.0).contains(&n) {
            return Err("blob.url: expiresIn must be 60..=604800 (SigV4 cap 7d)".to_string());
        }
    }
    match v["disposition"].as_str() {
        None | Some("") => {}
        Some("inline") | Some("attachment") => {
            if v["fileName"].as_str().unwrap_or("").is_empty() {
                return Err("blob.url: disposition requires fileName".to_string());
            }
        }
        Some(other) => {
            return Err(format!(
                "blob.url: disposition must be 'inline' or 'attachment' (got '{other}')"
            ));
        }
    }
    Ok(())
}

/// blob.url(key, opts?) — opts 非空走 url_ex（REQ-E）；空走现行 url()（完全兼容）。
#[op2]
#[string]
pub async fn op_blob_url_ex(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
    #[string] key: String,
    #[string] opts: Option<String>,
) -> Result<String, JsErrorBox> {
    if !super::blob::valid_key(&key) {
        return Ok(envelope_err("param", format!("invalid blob key '{key}'")));
    }
    let opts_v: serde_json::Value = match opts.as_deref() {
        Some("") | None => serde_json::json!({}),
        Some(s) => serde_json::from_str(s)
            .map_err(|e| JsErrorBox::generic(format!("blob.url: bad opts JSON: {e}")))?,
    };
    let has_opts = opts_v.get("expiresIn").is_some()
        || opts_v.get("disposition").is_some()
        || opts_v.get("fileName").is_some();
    let b = super::blob::backend_named(&state.borrow(), &name)?;
    if !has_opts && opts_v["kind"].as_str().unwrap_or("") != "caps" {
        // 现行路径（兼容面）：行为与签名不变。
        match b.url(&key).await {
            Ok(u) => Ok(ok_with(serde_json::json!({"url": u}))),
            Err(e) => Ok(prefixed_err_envelope(e.to_string())),
        }
    } else {
        if opts_v["kind"].as_str().unwrap_or("") != "caps"
            && let Err(m) = validate_url_ex(&opts_v)
        {
            return Ok(envelope_err("param", m));
        }
        match b.url_ex(&key, &opts_v).await {
            Ok(v) => Ok(ok_with(v)),
            Err(e) => Ok(prefixed_err_envelope(e.to_string())),
        }
    }
}

/// blob.urlCapabilities(name?) → `{maxTtlSeconds, supportsDisposition,
/// returnsUnauthenticatedLink}`。实现 = url_ex kind:"caps"（Err → 保守回落
/// {0,false,false}——不冒充能力）。
#[op2]
#[string]
pub async fn op_blob_url_capabilities(
    state: Rc<RefCell<OpState>>,
    #[string] name: String,
) -> Result<String, JsErrorBox> {
    let b = super::blob::backend_named(&state.borrow(), &name)?;
    let caps = match b.url_ex("", &serde_json::json!({"kind": "caps"})).await {
        Ok(v) => v,
        Err(_) => serde_json::json!({
            "maxTtlSeconds": 0, "supportsDisposition": false, "returnsUnauthenticatedLink": false
        }),
    };
    Ok(ok_with(caps))
}

#[cfg(test)]
#[path = "blob_meta_tests.rs"]
mod tests;
