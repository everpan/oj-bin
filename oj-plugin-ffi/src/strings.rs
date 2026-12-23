//! 宿主与插件共用的纯字符串/路径/错误分类语义（无 FFI 布局，不影响 ABI_VERSION）。
//! 收敛此前各写一份的实现：匿名路径通配匹配、DSN 方言前缀、凭据脱敏、SQLSTATE 分类。

/// 路径 → 段（去空段与尾斜杠；`"/a/b/"` → `["a","b"]`）。
pub fn split_segments(path: &str) -> Vec<&str> {
    path.split('/').filter(|s| !s.is_empty()).collect()
}

/// 段序列匹配（`*` 恰好一段 / `**` 跨段 ≥0 段；`**` 回溯试 0..=n 段）。
/// serve 的租户/匿名路径与 oj-auth 的 Bearer 免检集合必须共用这一份实现，
/// 避免一侧语义漂移造成越权。
pub fn segments_match(pat: &[&str], seg: &[&str]) -> bool {
    match (pat.first(), seg.first()) {
        (None, None) => true,
        (None, Some(_)) => false,
        (Some(p), _) if *p == "**" => (0..=seg.len()).any(|k| segments_match(&pat[1..], &seg[k..])),
        (Some(_), None) => false,
        (Some(p), Some(s)) => (*p == *s || *p == "*") && segments_match(&pat[1..], &seg[1..]),
    }
}

/// 路径列表匹配（`*` / `**` 通配）：供 serve 与 oj-auth 共用。
pub fn path_matches(list: &[String], path: &str) -> bool {
    let seg = split_segments(path);
    list.iter()
        .any(|p| segments_match(&split_segments(p), &seg))
}

/// DSN 前缀 → 规范方言名（`sqlite` / `mysql` / `postgres`）。
/// 宿主与 mysql/postgres 插件此前各写一份逐字相同实现；未知前缀按 sqlite 兜底。
pub fn dsn_dialect(dsn: &str) -> &'static str {
    if dsn.starts_with("mysql://") {
        "mysql"
    } else if dsn.starts_with("postgres://") || dsn.starts_with("postgresql://") {
        "postgres"
    } else {
        "sqlite"
    }
}

/// URL/DSN 脱敏：凭据段（`scheme://` 与 `@` 之间）换成 `***`，host/库名保留；
/// 非 URL 形态整串替换；不带 `@` 的 URL 原样返回。
pub fn redact_url(s: &str) -> String {
    let masked = match s.split_once("://") {
        Some((scheme, after_scheme)) => match after_scheme.find('@') {
            Some(at) => format!("{scheme}://***@{}", &after_scheme[at + 1..]),
            None => s.to_string(),
        },
        None => return "***".into(),
    };
    let Some((base, query)) = masked.split_once('?') else {
        return masked;
    };
    let redacted_q: Vec<String> = query
        .split('&')
        .map(|kv| match kv.split_once('=') {
            Some((k, _)) if is_sensitive_query_key(k) => format!("{k}=***"),
            _ => kv.to_string(),
        })
        .collect();
    format!("{base}?{}", redacted_q.join("&"))
}

fn is_sensitive_query_key(k: &str) -> bool {
    matches!(
        k.to_ascii_lowercase().as_str(),
        "password" | "passwd" | "pwd" | "secret" | "token" | "access_token" | "api_key" | "apikey"
    )
}

/// 自由文本中的 DSN 凭据段脱敏：逐段抹 `scheme://user@host` 的凭据，
/// 无 DSN 的文本逐字节原样返回（错误诊断用，避免日志回显密码）。
pub fn redact_text(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    let mut rest = msg;
    while let Some(pos) = rest.find("://") {
        let scheme_start = rest[..pos]
            .char_indices()
            .rev()
            .take_while(|(_, c)| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
            .map(|(i, _)| i)
            .last()
            .unwrap_or(pos);
        let auth_start = pos + 3;
        if scheme_start == pos {
            out.push_str(&rest[..auth_start]);
            rest = &rest[auth_start..];
            continue;
        }
        let tail = &rest[auth_start..];
        let auth_len = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '\'' | '"'))
            .unwrap_or(tail.len());
        let authority = &tail[..auth_len];
        match authority.rfind('@') {
            Some(at) => {
                out.push_str(&rest[..auth_start]);
                out.push_str("***");
                out.push_str(&authority[at..]);
            }
            None => out.push_str(&rest[..auth_start + auth_len]),
        }
        rest = &tail[auth_len..];
    }
    out.push_str(rest);
    out
}

/// SQLSTATE class（前两位）→ `(category, retryable, session_disposition)`。
/// 供 mysql/postgres/jdbc 三个 db 插件共用；只认标准类，未知类返回 None（调用方落 internal，禁止猜）。
/// `"0A"`（unsupported）为 JDBC `SQLFeatureNotSupportedException` 标准类，属超集；
/// mysql/pg 遇到该码时同样归类为 unsupported，与其「未收录落 internal」语义无冲突（此前二者亦未收录 0A）。
pub fn sqlstate_class(code: Option<&str>) -> Option<(&'static str, bool, &'static str)> {
    let class = code?.get(..2)?;
    Some(match class {
        "08" => ("connection", true, "close"),
        "0A" => ("unsupported", false, "keep"),
        "23" => ("constraint", false, "keep"),
        "40" => ("timeout", true, "keep"),
        "42" => ("syntax", false, "keep"),
        "53" => ("capacity", true, "keep"),
        "57" => ("cancelled", false, "keep"),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn given_wildcards_when_path_matches_then_star_single_double_star_multi() {
        let list = vec!["/public/*".into(), "/open/**".into()];
        assert!(path_matches(&list, "/public/a"));
        assert!(!path_matches(&list, "/public/a/b"));
        assert!(path_matches(&list, "/open"));
        assert!(path_matches(&list, "/open/a/b"));
    }

    #[test]
    fn given_dsn_when_dsn_dialect_then_three_known_and_sqlite_fallback() {
        assert_eq!(dsn_dialect("mysql://u:p@h/db"), "mysql");
        assert_eq!(dsn_dialect("postgres://u:p@h/db"), "postgres");
        assert_eq!(dsn_dialect("postgresql://u:p@h/db"), "postgres");
        assert_eq!(dsn_dialect("sqlite:a.db"), "sqlite");
    }

    #[test]
    fn given_credentials_when_redact_then_masked_without_host_loss() {
        assert_eq!(
            redact_url("mysql://u:p@host:3306/db?password=x&ssl=1"),
            "mysql://***@host:3306/db?password=***&ssl=1"
        );
        assert_eq!(redact_url("sqlite://db.sqlite"), "sqlite://db.sqlite");
        assert_eq!(redact_url("sqlite:a.db"), "***");
        assert_eq!(redact_url("plain-secret"), "***");
        assert_eq!(
            redact_text("err: mysql://u:p@host/db and pg://a:b@h2/x"),
            "err: mysql://***@host/db and pg://***@h2/x"
        );
        assert_eq!(redact_text("no dsn here"), "no dsn here");
    }

    #[test]
    fn given_sqlstate_when_class_then_standard_classes_and_unknown_fallback() {
        assert_eq!(
            sqlstate_class(Some("08006")),
            Some(("connection", true, "close"))
        );
        assert_eq!(
            sqlstate_class(Some("0A000")),
            Some(("unsupported", false, "keep"))
        );
        assert_eq!(
            sqlstate_class(Some("23505")),
            Some(("constraint", false, "keep"))
        );
        assert_eq!(
            sqlstate_class(Some("40001")),
            Some(("timeout", true, "keep"))
        );
        assert_eq!(
            sqlstate_class(Some("42601")),
            Some(("syntax", false, "keep"))
        );
        assert_eq!(
            sqlstate_class(Some("53300")),
            Some(("capacity", true, "keep"))
        );
        assert_eq!(
            sqlstate_class(Some("57014")),
            Some(("cancelled", false, "keep"))
        );
        assert_eq!(sqlstate_class(Some("22012")), None);
        assert_eq!(sqlstate_class(Some("2")), None);
        assert_eq!(sqlstate_class(None), None);
    }
}
