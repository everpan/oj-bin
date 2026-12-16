//! 表配置可写白名单、三层脱敏与 `"******"` 占位符回写还原（纯函数，无 IO）。

use std::collections::BTreeSet;

use serde_json::Value;

use crate::config_store::LOCAL_ONLY_SECTIONS;

pub const MASK: &str = "******";

/// 可经 `_system/config` 写入的顶层段（本机段与未知段一律拒绝，fail-safe）。
pub const WRITABLE_SECTIONS: &[&str] = &[
    "server",
    "vars",
    "db",
    "redis",
    "blob",
    "es",
    "broker",
    "kafkas",
    "rabbits",
    "smtp",
    "ldap",
    "auth",
    "oidc",
    "plugins",
    "tasks",
    "audit",
    "db_query",
    "db_trace",
    "ws",
    "work",
    "chrome",
    "http_sso",
    "tenant",
    "predict",
    "mgmt",
    "vector",
    "db_access",
    "db_client",
    "db_session",
    // platform 为表管理段（用户裁定 2026-12-16）：superadmin 可经表配置在线维护特权面
    // 拓扑（modules/root/trusted_paths/exec）——LOCAL_ONLY 写门禁对其解除；
    // 形状校验仍在装配期（deny_unknown_fields），坏段 reload 3 连败自动回滚兜底。
    "platform",
    "db_export",
    "db_import",
];

pub fn validate_writable_section(
    section: &str,
    config_dsn_section: Option<&str>,
) -> Result<(), String> {
    if LOCAL_ONLY_SECTIONS.contains(&section)
        || Some(section) == config_dsn_section
        || !WRITABLE_SECTIONS.contains(&section)
    {
        return Err(format!(
            "section '{section}' is not writable via table config"
        ));
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct RedactedConfig {
    pub doc: Value,
    pub masked_paths: BTreeSet<String>,
}

/// 不透明子树（默认叶子脱敏，仅放行非密连接/超时/开关等标量键；数值与布尔恒保留）。
const OPAQUE_SECTIONS: &[&str] = &["auth", "ldap", "smtp", "plugins"];
const SAFE_SCALAR_KEYS: &[&str] = &[
    "host",
    "port",
    "url",
    "endpoint",
    "driver",
    "region",
    "bucket",
    "database",
    "user",
    "username",
    "tls",
    "ssl",
    "use_tls",
    "enabled",
    "secure",
    "same_site",
    "csrf_cookie",
    "csrf_header",
    "timeout",
    "timeout_ms",
    "connect_timeout_ms",
    "max_connections",
    "pool_size",
    "signing_method",
    "anonymous_paths",
    "issuer",
    "audience",
    "access_token_duration",
    "refresh_token_duration",
    "name",
    "dir",
    "prefix",
    "mode",
    "kind",
];

/// `-c` 参数的展示形态：DSN 打码 userinfo/敏感 query（ReloadMeta.config_path 供
/// health/GET 摘要回显——health 匿名可访问，绝不回显明文口令），其余原样。
pub(crate) fn config_display_path(raw: Option<&str>) -> String {
    raw.and_then(redact_dsn_shape)
        .unwrap_or_else(|| raw.unwrap_or_default().to_string())
}

/// sha256 对**脱敏后** doc 计算：GET 摘要与审计流水共用同一口径（明文 sha 会构成
/// 离线猜密钥 oracle），代际 ↔ sha 可互相对账。
pub fn redacted_sha256(doc: &Value) -> String {
    use sha2::{Digest, Sha256};
    let text = serde_json::to_string(&redact_config(doc).doc).unwrap_or_default();
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

pub fn redact_config(doc: &Value) -> RedactedConfig {
    let mut masked_paths = BTreeSet::new();
    let redacted = redact_node(doc, "", None, &mut masked_paths);
    RedactedConfig {
        doc: redacted,
        masked_paths,
    }
}

fn redact_node(
    node: &Value,
    path: &str,
    key: Option<&str>,
    masked: &mut BTreeSet<String>,
) -> Value {
    match node {
        Value::Object(map) => {
            let section = path.split('.').next().unwrap_or("");
            let opaque = OPAQUE_SECTIONS.contains(&section);
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                let child_path = if path.is_empty() {
                    k.clone()
                } else {
                    format!("{path}.{k}")
                };
                if let Value::String(s) = v {
                    if s.starts_with("ENC[") {
                        out.insert(k.clone(), v.clone());
                        continue;
                    }
                    if let Some(dsn) = redact_dsn_shape(s) {
                        if dsn != *s {
                            masked.insert(child_path);
                        }
                        out.insert(k.clone(), Value::String(dsn));
                        continue;
                    }
                    if is_sensitive_key(k)
                        || (opaque && !SAFE_SCALAR_KEYS.contains(&k.as_str()) && !s.is_empty())
                    {
                        masked.insert(child_path);
                        out.insert(k.clone(), Value::String(MASK.into()));
                        continue;
                    }
                }
                out.insert(k.clone(), redact_node(v, &child_path, Some(k), masked));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(
            arr.iter()
                .enumerate()
                .map(|(i, v)| redact_node(v, &format!("{path}.{i}"), key, masked))
                .collect(),
        ),
        Value::String(s) if is_sensitive_key(key.unwrap_or("")) && !s.starts_with("ENC[") => {
            if !s.is_empty() {
                masked.insert(path.to_string());
            }
            Value::String(if s.is_empty() {
                String::new()
            } else {
                MASK.into()
            })
        }
        other => other.clone(),
    }
}

fn is_sensitive_key(k: &str) -> bool {
    let lower = k.to_ascii_lowercase();
    if lower.ends_with("_duration")
        || lower.ends_with("_ttl")
        || lower.ends_with("_timeout")
        || lower.ends_with("_secs")
        || lower.ends_with("_ms")
    {
        return false;
    }
    [
        "pass",
        "pwd",
        "secret",
        "token",
        "cred",
        "authorization",
        "pw",
    ]
    .iter()
    .any(|w| lower.contains(w))
        || lower
            .split(['_', '-'])
            .any(|seg| matches!(seg, "key" | "pwd" | "pw"))
}

/// 保留 DSN 形态脱敏：`scheme://user:******@host/db?k=v`，敏感 query 值换 `******`。
/// 亦用于 `config_path` 回显打码：`-c DSN` 时 ReloadMeta/health/GET 摘要绝不回显明文
/// userinfo（health 端点匿名可访问，泄漏面比认证端点更大）。
pub(crate) fn redact_dsn_shape(s: &str) -> Option<String> {
    let (scheme, rest) = s.split_once("://")?;
    let (auth_host, query) = match rest.split_once('?') {
        Some((a, q)) => (a, Some(q)),
        None => (rest, None),
    };
    let mut changed = false;
    let auth_out = if let Some(at) = auth_host.rfind('@') {
        let (userinfo, host) = (&auth_host[..at], &auth_host[at + 1..]);
        if let Some(colon) = userinfo.find(':') {
            if &userinfo[colon + 1..] != MASK {
                changed = true;
            }
            format!("{}:{MASK}@{host}", &userinfo[..colon])
        } else {
            auth_host.to_string()
        }
    } else {
        auth_host.to_string()
    };
    let q_out = query.map(|q| {
        q.split('&')
            .map(|kv| match kv.split_once('=') {
                Some((k, v)) if is_sensitive_key(k) && v != MASK => {
                    changed = true;
                    format!("{k}={MASK}")
                }
                _ => kv.to_string(),
            })
            .collect::<Vec<_>>()
            .join("&")
    });
    if !changed {
        return None;
    }
    Some(match q_out {
        Some(q) => format!("{scheme}://{auth_out}?{q}"),
        None => format!("{scheme}://{auth_out}"),
    })
}

/// 回写还原：仅 `masked_paths` 中的路径允许 `"******"`；DSN 仅替换密码段，保留新 query 参数。
pub fn restore_masked_secrets(
    incoming: &Value,
    stored: &Value,
    masked_paths: &BTreeSet<String>,
) -> Result<Value, String> {
    restore_node(incoming, stored, "", masked_paths)
}

fn restore_node(
    incoming: &Value,
    stored: &Value,
    path: &str,
    masked: &BTreeSet<String>,
) -> Result<Value, String> {
    match incoming {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                let child_path = if path.is_empty() {
                    k.clone()
                } else {
                    format!("{path}.{k}")
                };
                let child_stored = stored.get(k).unwrap_or(&Value::Null);
                out.insert(
                    k.clone(),
                    restore_node(v, child_stored, &child_path, masked)?,
                );
            }
            Ok(Value::Object(out))
        }
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for (i, v) in arr.iter().enumerate() {
                let child_stored = stored.get(i).unwrap_or(&Value::Null);
                out.push(restore_node(
                    v,
                    child_stored,
                    &format!("{path}.{i}"),
                    masked,
                )?);
            }
            Ok(Value::Array(out))
        }
        Value::String(s) if s.contains(MASK) => {
            if !masked.contains(path) {
                return Err(format!("literal {MASK} at unmasked or new path '{path}'"));
            }
            let Some(orig) = stored.as_str() else {
                return Err(format!("masked path '{path}' missing in stored config"));
            };
            if s == MASK {
                return Ok(Value::String(orig.to_string()));
            }
            if let Some(restored) = restore_dsn_password(s, orig) {
                return Ok(Value::String(restored));
            }
            Err(format!("invalid masked DSN at '{path}'"))
        }
        other => Ok(other.clone()),
    }
}

/// 将 `incoming_dsn` 中的 `user:******@` 与敏感 query `******` 替换回 `stored_dsn` 的原值。
fn restore_dsn_password(incoming_dsn: &str, stored_dsn: &str) -> Option<String> {
    let (i_scheme, i_rest) = incoming_dsn.split_once("://")?;
    let (s_scheme, s_rest) = stored_dsn.split_once("://")?;
    if i_scheme != s_scheme {
        return None;
    }
    let (i_auth, i_query) = match i_rest.split_once('?') {
        Some((a, q)) => (a, Some(q)),
        None => (i_rest, None),
    };
    let (s_auth, s_query) = match s_rest.split_once('?') {
        Some((a, q)) => (a, Some(q)),
        None => (s_rest, None),
    };
    let (i_user, i_host) = i_auth.rsplit_once('@')?;
    let (s_user, s_host) = s_auth.rsplit_once('@')?;
    if i_host != s_host {
        return None;
    }
    let (i_name, i_pw) = i_user.split_once(':')?;
    let (s_name, s_pw) = s_user.split_once(':')?;
    if i_name != s_name || i_pw != MASK {
        return None;
    }
    let q_out = match i_query {
        Some(q) => {
            let mut parts = Vec::new();
            for kv in q.split('&') {
                match kv.split_once('=') {
                    Some((k, v)) if v == MASK && is_sensitive_key(k) => {
                        let orig = s_query.and_then(|sq| {
                            sq.split('&').find_map(|skv| {
                                skv.split_once('=')
                                    .and_then(|(sk, sv)| (sk == k).then_some(sv))
                            })
                        })?;
                        parts.push(format!("{k}={orig}"));
                    }
                    _ => parts.push(kv.to_string()),
                }
            }
            format!("?{}", parts.join("&"))
        }
        None => String::new(),
    };
    Some(format!("{i_scheme}://{i_name}:{s_pw}@{i_host}{q_out}"))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::config_store::LOCAL_ONLY_SECTIONS;

    #[test]
    fn given_forbidden_section_when_validate_writable_then_rejected() {
        // Given: 本机禁改段、CLI --config 自身段、未知段与合法段
        for bad in ["fs", "secrets", "plugins_dir", "mounts", "unknown"] {
            assert!(validate_writable_section(bad, Some("db")).is_err(), "{bad}");
        }
        assert!(validate_writable_section("db", Some("db")).is_err());
        // platform 已转表管理段（用户裁定 2026-12-16）可写，但仍不得作为 --config 自身段
        assert!(validate_writable_section("platform", Some("platform")).is_err());

        // When / Then: 白名单内业务/基础设施段放行
        for ok in [
            "vars", "auth", "server", "plugins", "tasks", "predict", "vector", "platform",
        ] {
            assert!(validate_writable_section(ok, Some("db")).is_ok(), "{ok}");
        }
    }

    #[test]
    fn given_cli_config_arg_when_display_then_dsn_masked_and_yaml_path_kept() {
        assert_eq!(
            config_display_path(Some("mysql://root:hunter2@10.0.0.5:3306/oj")),
            "mysql://root:******@10.0.0.5:3306/oj"
        );
        assert_eq!(config_display_path(Some("config.yaml")), "config.yaml");
        assert_eq!(config_display_path(None), "");
    }

    #[test]
    fn given_known_sections_when_check_drift_then_writable_plus_local_covers_known_keys() {
        // Given / When / Then: 核心 known_top_level_keys 与策略表无漂移
        let known = only_js::config::known_top_level_keys();
        for k in known {
            let allowed = LOCAL_ONLY_SECTIONS.contains(k) || WRITABLE_SECTIONS.contains(k);
            assert!(allowed, "known section {k} missing from policy lists");
        }
    }

    #[test]
    fn given_nested_url_and_key_secrets_when_redact_then_all_masked() {
        // Given: URL userinfo/query、敏感键、ENC 密文、auth/ldap 不透明子树与普通端口/超时
        let doc = serde_json::json!({
            "db": {"default": "mysql://root:hunter2@127.0.0.1:3306/app?password=pw2&charset=utf8"},
            "auth": {
                "jwt_secret": "top-secret",
                "signing_method": "HS256",
                "access_token_duration": "60s",
                "anonymous_paths": ["/auth/login"]
            },
            "ldap": {
                "url": "ldap://dc.corp:389",
                "bind_pw": "ldap-pw",
                "bind_dn": "cn=svc,dc=corp",
                "port": 389,
                "use_tls": false
            },
            "redis": {"default": "ENC[abc==]"},
            "vars": {"API_TOKEN": "tok-1", "PORT": 3000}
        });

        // When: 三层脱敏
        let red = redact_config(&doc);

        // Then: userinfo 与 query 打码且保留 host/charset；敏感键打码；ENC 原样；安全标量保留
        let out = &red.doc;
        assert_eq!(
            out["db"]["default"],
            "mysql://root:******@127.0.0.1:3306/app?password=******&charset=utf8"
        );
        assert_eq!(out["auth"]["jwt_secret"], "******");
        assert_eq!(out["auth"]["signing_method"], "HS256");
        assert_eq!(out["auth"]["access_token_duration"], "60s");
        assert_eq!(out["ldap"]["bind_pw"], "******");
        assert_eq!(out["ldap"]["bind_dn"], "******");
        assert_eq!(out["ldap"]["port"], 389);
        assert_eq!(out["ldap"]["use_tls"], false);
        assert_eq!(out["redis"]["default"], "ENC[abc==]");
        assert_eq!(out["vars"]["API_TOKEN"], "******");
        assert_eq!(out["vars"]["PORT"], 3000);
        for p in [
            "db.default",
            "auth.jwt_secret",
            "ldap.bind_pw",
            "ldap.bind_dn",
            "vars.API_TOKEN",
        ] {
            assert!(red.masked_paths.contains(p), "missing masked path {p}");
        }
        assert!(!red.masked_paths.contains("auth.signing_method"));

        // config_path 回显打码：无 query 的裸 DSN 同样仅露 userinfo 名与 host
        assert_eq!(
            redact_dsn_shape("mysql://root:hunter2@10.0.0.5:3306/oj").as_deref(),
            Some("mysql://root:******@10.0.0.5:3306/oj")
        );
        // 非 DSN（yaml 路径）原样保留
        assert_eq!(redact_dsn_shape("config.yaml"), None);
    }

    #[test]
    fn given_masked_placeholder_on_existing_path_when_restore_then_stored_secret_restored_and_new_query_params_kept()
     {
        // Given: GET 脱敏结果（用户改了非密 query 参数 sslmode=require）
        let stored = serde_json::json!({
            "db": {"default": "mysql://root:hunter2@127.0.0.1:3306/app?sslmode=disable"},
            "auth": {"jwt_secret": "top-secret"}
        });
        let red = redact_config(&stored);
        let mut incoming = red.doc.clone();
        incoming["db"]["default"] = "mysql://root:******@127.0.0.1:3306/app?sslmode=require".into();

        // When: 占位符回写还原
        let restored = restore_masked_secrets(&incoming, &stored, &red.masked_paths).unwrap();

        // Then: 密钥还原，新 query 参数保留
        assert_eq!(
            restored["db"]["default"],
            "mysql://root:hunter2@127.0.0.1:3306/app?sslmode=require"
        );
        assert_eq!(restored["auth"]["jwt_secret"], "top-secret");
    }

    #[test]
    fn given_literal_mask_on_unmasked_path_when_restore_then_error_400() {
        // Given: 存储值未脱敏（或新增键）却提交字面量 ******，以及非 DSN 串内嵌 ****** 篡改
        let stored = serde_json::json!({"vars": {"PORT": "3000"}, "auth": {"jwt_secret": "s3"}});
        let masked = BTreeSet::from(["auth.jwt_secret".to_string()]);
        let bad_new =
            serde_json::json!({"vars": {"PORT": "******"}, "auth": {"jwt_secret": "******"}});
        let bad_partial =
            serde_json::json!({"vars": {"PORT": "3000"}, "auth": {"jwt_secret": "prefix-******"}});

        // When / Then: 两者均拒绝
        assert!(restore_masked_secrets(&bad_new, &stored, &masked).is_err());
        assert!(restore_masked_secrets(&bad_partial, &stored, &masked).is_err());
    }
}
