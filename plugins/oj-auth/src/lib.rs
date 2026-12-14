//! oj-auth：auth 轴守卫 cdylib 插件（auth 解耦）。只含守卫（验签 + 匿名匹配）；
//! login/refresh/logout 端点已 JS 化（sample/src/auth/），本插件无 db/kv 依赖。
//! cfg 契约：init cfg = {"jwt_secret","signing_method","anonymous_paths":[...],"cookie":{...}} JSON
//! （cookie 会话形态，oj-4；缺省关闭 = 纯 Bearer）。

use oj_plugin_ffi::{AuthGuardVtable, HostContext, PluginDescriptor, RArc, RResult, RString};
use std::sync::OnceLock;

/// access token 载荷（与 core bridge crypto.rs Claims 同形，同发布：自定义
/// claim 平铺进顶层，verify 后经 user.claims 读回——svc/scopes/act 等）。
#[derive(serde::Serialize, serde::Deserialize)]
struct Claims {
    sub: String,
    /// 缺省 `[]`（v0.2.2）：生态方用第三方 JWT 库签发、payload 缺 roles 键时不再
    /// 反序列化失败（误导性 401），而是 roles=[] → 写门禁 403 + 自诊文案（与
    /// `jwt.sign` 的 roles 缺省 [] 同口径）。
    #[serde(default)]
    roles: Vec<String>,
    iat: u64,
    exp: u64,
    #[serde(default, flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(serde::Deserialize)]
struct GuardCfg {
    /// 扫描模式 init cfg = "{}"（auth 未声明）→ 空 secret 守卫仍可建（fail-closed：
    /// 任何 Bearer 都验签失败）；装配层注入真实 cfg（清单/扫描同一路径）。
    #[serde(default)]
    jwt_secret: String,
    #[serde(default = "default_alg")]
    signing_method: String,
    #[serde(default)]
    anonymous_paths: Vec<String>,
    /// cookie 会话形态（ABI 9 / oj-4）。缺省 disabled = 行为与纯 Bearer 完全一致。
    #[serde(default)]
    cookie: CookieCfg,
}

/// cookie 会话配置（enabled=false 时全部字段无效）。
#[derive(serde::Deserialize, Clone)]
#[serde(default)]
struct CookieCfg {
    enabled: bool,
    /// session cookie 名（值为与 Bearer 同 secret/alg 签的 JWT）。
    name: String,
    /// Set-Cookie 的 SameSite（登录端点签发用；守卫只验签不签发）。
    same_site: String,
    secure: bool,
    /// session 签发时长（秒）；守卫侧以 JWT exp 为准，本值仅供文档/示例对齐。
    ttl_secs: u64,
    /// CSRF 双提交：非安全方法要求本 cookie 值 == 本头值（头名小写比较）。
    csrf_cookie: String,
    csrf_header: String,
}

impl Default for CookieCfg {
    fn default() -> Self {
        Self {
            enabled: false,
            name: "oj_sess".into(),
            same_site: "Lax".into(),
            secure: false,
            ttl_secs: 86_400,
            csrf_cookie: "oj_csrf".into(),
            csrf_header: "x-csrf-token".into(),
        }
    }
}

fn default_alg() -> String {
    "HS256".into()
}

struct Guard {
    dec: jsonwebtoken::DecodingKey,
    alg: jsonwebtoken::Algorithm,
    anon: Vec<String>,
    cookie: CookieCfg,
}

static GUARD: OnceLock<Guard> = OnceLock::new();

impl Guard {
    fn new(cfg: &GuardCfg) -> Result<Self, String> {
        let alg = match cfg.signing_method.as_str() {
            "HS256" => jsonwebtoken::Algorithm::HS256,
            "HS384" => jsonwebtoken::Algorithm::HS384,
            "HS512" => jsonwebtoken::Algorithm::HS512,
            other => return Err(format!("signing_method '{other}' not supported")),
        };
        Ok(Self {
            dec: jsonwebtoken::DecodingKey::from_secret(cfg.jwt_secret.as_bytes()),
            alg,
            anon: cfg.anonymous_paths.clone(),
            cookie: cfg.cookie.clone(),
        })
    }

    /// 路径通配匹配：**与 `serve::path_matches` 同语义的两份实现之一**（插件不能依赖
    /// server crate，两处各自持有、注释互指；改一侧必须同步另一侧与两侧单测矩阵）。
    ///
    /// v0.1.20 统一语义：字面 / `*` 恰好一段（尾 `/*` 仍是严格一层，**不**再像旧版那样
    /// 任意深度）/ `**` 跨段（≥0 段）。旧版尾 `*` 是 `starts_with` 任意深度，与自身注释
    /// 和文档矛盾 —— 收紧后深路径请显式写 `/x/**`（迁移提示见 CHANGELOG v0.1.20）。
    fn is_anonymous(&self, path: &str) -> bool {
        let seg: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        self.anon.iter().any(|p| {
            let pat: Vec<&str> = p.split('/').filter(|s| !s.is_empty()).collect();
            segments_match(&pat, &seg)
        })
    }

    /// 验签 + exp（leeway 0）；null = 匿名放行；对象 = {"id","roles","claims"}。
    /// ABI 9 四参决策树：匿名 → Bearer → cookie 会话（含 CSRF 双提交）→ 401。
    /// headers = 全部请求头 JSON（小写名 → 值；宿主保证小写名，本侧头名比较再降一级保险）。
    fn verify(
        &self,
        path: &str,
        method: &str,
        authorization: &str,
        headers: &str,
    ) -> Result<serde_json::Value, String> {
        if self.is_anonymous(path) {
            return Ok(serde_json::Value::Null);
        }
        if let Ok(v) = self.verify_bearer(authorization) {
            return Ok(v);
        }
        if self.cookie.enabled {
            match self.verify_cookie(method, headers) {
                Ok(v) => return Ok(v),
                // 会话已建立、CSRF 不过的错透出具体消息（客户端要这个区分）；
                // 会话本身无效则吞掉、落到统一的 401 文案（不泄露哪条路失败）。
                Err(CookieErr::Csrf(msg)) => return Err(msg),
                Err(CookieErr::Session) => {}
            }
        }
        Err("missing or invalid bearer token".to_string())
    }

    fn verify_bearer(&self, authorization: &str) -> Result<serde_json::Value, String> {
        let token = authorization
            .strip_prefix("Bearer ")
            .ok_or("missing or invalid bearer token")?;
        self.verify_jwt(token)
    }

    /// cookie 会话：session cookie 值为同 secret/alg 的 JWT；非安全方法
    ///（GET/HEAD/OPTIONS 之外）叠 CSRF 双提交（csrf cookie 值 == csrf 头值）。
    /// Session 错 = 会话无效（→ 统一 401）；Csrf 错 = 会话有效但双提交不过。
    fn verify_cookie(&self, method: &str, headers: &str) -> Result<serde_json::Value, CookieErr> {
        let hdrs: serde_json::Value =
            serde_json::from_str(headers).unwrap_or(serde_json::Value::Null);
        let cookie_hdr = hdrs["cookie"].as_str().unwrap_or("");
        let session = cookie_value(cookie_hdr, &self.cookie.name).ok_or(CookieErr::Session)?;
        let user = self.verify_jwt(session).map_err(|_| CookieErr::Session)?;
        if !matches!(method, "GET" | "HEAD" | "OPTIONS") {
            let want = cookie_value(cookie_hdr, &self.cookie.csrf_cookie)
                .ok_or_else(|| CookieErr::Csrf("missing or invalid csrf token".into()))?;
            let got = hdrs
                .as_object()
                .and_then(|m| {
                    m.iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case(&self.cookie.csrf_header))
                })
                .and_then(|(_, v)| v.as_str())
                .ok_or_else(|| CookieErr::Csrf("missing or invalid csrf token".into()))?;
            if want != got {
                return Err(CookieErr::Csrf("missing or invalid csrf token".into()));
            }
        }
        Ok(user)
    }

    fn verify_jwt(&self, token: &str) -> Result<serde_json::Value, String> {
        let mut v = jsonwebtoken::Validation::new(self.alg);
        v.leeway = 0;
        v.validate_exp = true;
        v.validate_aud = false;
        let claims = jsonwebtoken::decode::<Claims>(token, &self.dec, &v)
            .map(|d| d.claims)
            .map_err(|_| "missing or invalid bearer token".to_string())?;
        Ok(serde_json::json!({
            "id": claims.sub,
            "roles": claims.roles,
            "claims": claims,
        }))
    }
}

/// cookie 会话内部错误分类：会话无效（→ 统一 401 文案）vs CSRF 双提交不过
/// （→ 透出 "missing or invalid csrf token"，客户端需要这个区分）。
enum CookieErr {
    /// 会话无效（→ 统一 401 文案，消息不读出）。
    Session,
    Csrf(String),
}

/// 从 Cookie 头取单个 cookie 值（`;` 分段、`k=v` trim）。
/// ponytail：不做 percent-decode——session/CSRF 值是 base64url/hex，天然无 %XX；
/// 浏览器编码侧如需解码由其负责（真实依赖出现再加 owned 解码路径）。
fn cookie_value<'a>(cookie_hdr: &'a str, name: &str) -> Option<&'a str> {
    cookie_hdr.split(';').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k.trim() == name).then(|| v.trim())
    })
}

static VTABLE: AuthGuardVtable = AuthGuardVtable { verify };

extern "C" fn verify(
    path: RString,
    method: RString,
    authorization: RString,
    headers: RString,
) -> RResult<RString, RString> {
    oj_plugin_ffi::catch_value(
        || {
            let Some(g) = GUARD.get() else {
                return RResult::Err(RString::from("oj-auth: init not called"));
            };
            match g.verify(&path[..], &method[..], &authorization[..], &headers[..]) {
                Ok(v) => RResult::Ok(RString::from(v.to_string())),
                Err(msg) => RResult::Err(RString::from(msg.as_str())),
            }
        },
        RResult::Err(RString::from("panic in oj-auth verify")),
    )
}

fn init(host: RArc<HostContext>, cfg: RString) -> RResult<PluginDescriptor, RString> {
    let parsed: GuardCfg = match serde_json::from_str(&cfg[..]) {
        Ok(c) => c,
        Err(e) => return RResult::Err(RString::from(format!("oj-auth cfg: {e}"))),
    };
    let guard = match Guard::new(&parsed) {
        Ok(g) => g,
        Err(e) => return RResult::Err(RString::from(e)),
    };
    // set 失败 = 同进程二次 init（多装配/测试重载同一 dylib）换了个 cfg：OnceLock 已占，
    // **沿用首份 cfg**（生产单次装配不触发）。warn 一条让「第二份被忽略」可观测，
    // 不 panic、不 fail init。
    if GUARD.set(guard).is_err() {
        (host.log)(
            3,
            RString::from(
                "oj-auth: guard already initialized — keeping the first cfg, new cfg ignored",
            ),
        );
    }
    RResult::Ok(PluginDescriptor {
        name: RString::from("auth"),
        semver: RString::from(env!("CARGO_PKG_VERSION")),
        abi_version: oj_plugin_ffi::ABI_VERSION,
        fingerprint: RString::from(oj_plugin_ffi::HOST_FINGERPRINT),
        desc: RString::from(
            "auth 轴守卫 cdylib 插件：JWT 验签 + 匿名路径匹配（迁自 server/auth.rs）",
        ),
    })
}

/// 段序列匹配（`*` 恰好一段 / `**` 跨段 ≥0 段；与 server 侧 `segments_match` 同形）。
///
/// `**` 用回溯试 0..=n 段：模式与路径都很短（路径段数 < 20），开销可忽略。
fn segments_match(pat: &[&str], seg: &[&str]) -> bool {
    match (pat.first(), seg.first()) {
        (None, None) => true,
        (None, Some(_)) => false,
        (Some(p), _) if *p == "**" => (0..=seg.len()).any(|k| segments_match(&pat[1..], &seg[k..])),
        (Some(_), None) => false,
        (Some(p), Some(s)) => (*p == *s || *p == "*") && segments_match(&pat[1..], &seg[1..]),
    }
}

oj_plugin_ffi::oj_plugin_entry!(init, auth => &VTABLE);

#[cfg(test)]
mod tests {
    use super::*;
    use oj_plugin_ffi::RBytes;

    fn guard() -> Guard {
        Guard::new(&GuardCfg {
            jwt_secret: "s3cret".into(),
            signing_method: "HS256".into(),
            anonymous_paths: vec!["/health".into(), "/auth/*".into()],
            cookie: CookieCfg::default(),
        })
        .unwrap()
    }

    /// cookie 形态守卫：enabled + 非匿名路径 /me。
    fn guard_cookie() -> Guard {
        Guard::new(&GuardCfg {
            jwt_secret: "s3cret".into(),
            signing_method: "HS256".into(),
            anonymous_paths: vec![],
            cookie: CookieCfg {
                enabled: true,
                ..CookieCfg::default()
            },
        })
        .unwrap()
    }

    fn sign(g: &Guard, sub: &str, roles: &[&str], exp_offset: i64) -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let claims = serde_json::json!({
            "sub": sub, "roles": roles,
            "iat": now, "exp": now + exp_offset,
        });
        jsonwebtoken::encode(
            &jsonwebtoken::Header::new(g.alg),
            &claims,
            &jsonwebtoken::EncodingKey::from_secret(b"s3cret"),
        )
        .unwrap()
    }

    /// 与 `serve::path_matches` 同语义矩阵（防两处实现漂移；v0.1.20）。
    #[test]
    fn anonymous_matching() {
        let g = guard();
        assert!(g.is_anonymous("/health") && g.is_anonymous("/auth/login"));
        assert!(!g.is_anonymous("/auth") && !g.is_anonymous("/me"));
        // 尾 `/*` 严格一层：不命中两层（旧版 starts_with 会命中，v0.1.20 收紧）。
        assert!(!g.is_anonymous("/auth/a/b"));
    }

    #[test]
    fn anonymous_matching_glob_forms() {
        let g = Guard::new(&GuardCfg {
            jwt_secret: "s3cret".into(),
            signing_method: "HS256".into(),
            anonymous_paths: vec![
                "/public/**".into(),
                "/pub/anchor/*/states".into(),
                "/a/*/b/*".into(),
            ],
            cookie: CookieCfg::default(),
        })
        .unwrap();
        // `**` 跨段（≥0 段）
        assert!(g.is_anonymous("/public"));
        assert!(g.is_anonymous("/public/a"));
        assert!(g.is_anonymous("/public/a/b/c"));
        assert!(!g.is_anonymous("/publik/a"));
        // 中段 `*`：恰好一段
        assert!(g.is_anonymous("/pub/anchor/v1c/states"));
        assert!(!g.is_anonymous("/pub/anchor/v1c/x/states"));
        assert!(!g.is_anonymous("/pub/anchor/v1c/states/x"));
        // 单模式多 `*`
        assert!(g.is_anonymous("/a/1/b/2"));
        assert!(!g.is_anonymous("/a/1/b/2/3"));
    }

    #[test]
    fn verify_anonymous_valid_tampered_expired() {
        let g = guard();
        assert_eq!(
            g.verify("/health", "GET", "", "").unwrap(),
            serde_json::Value::Null
        );
        let t = sign(&g, "1", &["admin"], 60);
        let u = g.verify("/me", "GET", &format!("Bearer {t}"), "").unwrap();
        assert_eq!(u["id"], "1");
        assert_eq!(u["roles"][0], "admin");
        assert!(g.verify("/me", "GET", &format!("Bearer {t}x"), "").is_err());
        assert!(g.verify("/me", "GET", "no-bearer", "").is_err());
        assert!(g.verify("/me", "GET", "", "").is_err());
        let past = sign(&g, "1", &[], -60);
        assert!(
            g.verify("/me", "GET", &format!("Bearer {past}"), "")
                .is_err()
        );
    }

    /// claims 透传（与 crypto.rs jwt.sign 孪生，spec 2026-11-11）：自定义 claim
    /// 平铺进 JWT 顶层，verify 后经 user.claims 读回；旧 token（无自定义键）
    /// claims 键集不变（字节兼容，Review Focus 1）。
    #[test]
    fn verify_passthrough_custom_claims_and_legacy_shape() {
        let g = guard();
        let now: i64 = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let mk = |extra: serde_json::Value| {
            let mut claims = serde_json::json!({
                "sub": "9", "roles": ["staff"],
                "iat": now, "exp": now + 60,
            });
            for (k, v) in extra.as_object().unwrap() {
                claims[k.as_str()] = v.clone();
            }
            jsonwebtoken::encode(
                &jsonwebtoken::Header::new(g.alg),
                &claims,
                &jsonwebtoken::EncodingKey::from_secret(b"s3cret"),
            )
            .unwrap()
        };
        // 自定义 claim（svc/scopes）→ 平铺进顶层，verify 后 user.claims 可读回。
        let t = mk(serde_json::json!({"svc": "b1", "scopes": ["read"]}));
        let u = g.verify("/me", "GET", &format!("Bearer {t}"), "").unwrap();
        assert_eq!(u["claims"]["svc"], "b1");
        assert_eq!(u["claims"]["scopes"][0], "read");
        // 旧 token（无自定义键）→ claims 键集恰为 {sub,roles,iat,exp}。
        let legacy = mk(serde_json::json!({}));
        let u2 = g
            .verify("/me", "GET", &format!("Bearer {legacy}"), "")
            .unwrap();
        let mut keys: Vec<&str> = u2["claims"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["exp", "iat", "roles", "sub"]);
    }

    /// cookie 关闭（缺省）→ cookie 一律不认，行为与纯 Bearer 一致。
    #[test]
    fn cookie_disabled_ignores_session_cookie() {
        let g = guard();
        let t = sign(&g, "1", &[], 60);
        let hdrs = format!(r#"{{"cookie":"oj_sess={t}"}}"#);
        assert!(g.verify("/me", "GET", "", &hdrs).is_err());
    }

    /// cookie 开启：GET + 有效 session cookie → user；过期/篡改 → 401。
    #[test]
    fn cookie_session_get_ok_expired_tampered_err() {
        let g = guard_cookie();
        let t = sign(&g, "7", &["editor"], 60);
        let hdrs = format!(r#"{{"cookie":"oj_sess={t}"}}"#);
        let u = g.verify("/me", "GET", "", &hdrs).unwrap();
        assert_eq!(u["id"], "7");
        assert_eq!(u["roles"][0], "editor");
        // 篡改 + 过期 + 无 cookie 头。
        let bad = format!(r#"{{"cookie":"oj_sess={t}x"}}"#);
        assert!(g.verify("/me", "GET", "", &bad).is_err());
        let past = sign(&g, "7", &[], -60);
        let old = format!(r#"{{"cookie":"oj_sess={past}"}}"#);
        assert!(g.verify("/me", "GET", "", &old).is_err());
        assert!(g.verify("/me", "GET", "", "{}").is_err());
    }

    /// CSRF 双提交：cookie 会话的非安全方法要求 csrf cookie == csrf 头；Bearer 不查。
    #[test]
    fn cookie_session_csrf_double_submit() {
        let g = guard_cookie();
        let t = sign(&g, "7", &[], 60);
        let ok = format!(r#"{{"cookie":"oj_sess={t}; oj_csrf=tok1","x-csrf-token":"tok1"}}"#);
        assert_eq!(g.verify("/me", "POST", "", &ok).unwrap()["id"], "7");
        // 缺 csrf 头 / 值不匹配 / 缺 csrf cookie。
        let no_hdr = format!(r#"{{"cookie":"oj_sess={t}; oj_csrf=tok1"}}"#);
        let e = g.verify("/me", "POST", "", &no_hdr).unwrap_err();
        assert_eq!(e, "missing or invalid csrf token");
        let mismatch = format!(r#"{{"cookie":"oj_sess={t}; oj_csrf=tok1","x-csrf-token":"tok2"}}"#);
        assert!(g.verify("/me", "POST", "", &mismatch).is_err());
        let no_csrf_cookie = format!(r#"{{"cookie":"oj_sess={t}","x-csrf-token":"tok1"}}"#);
        assert!(g.verify("/me", "POST", "", &no_csrf_cookie).is_err());
        // 安全方法不查 CSRF。
        assert_eq!(g.verify("/me", "GET", "", &no_hdr).unwrap()["id"], "7");
        assert_eq!(g.verify("/me", "HEAD", "", &no_hdr).unwrap()["id"], "7");
        // Bearer 命中不查 CSRF（即便 cookie 烂）。
        let bt = sign(&g, "9", &[], 60);
        assert_eq!(
            g.verify("/me", "POST", &format!("Bearer {bt}"), &no_hdr)
                .unwrap()["id"],
            "9"
        );
        // 头名大小写不敏感（宿主给的是小写名，插件侧再兜一层）。
        let upper = format!(r#"{{"cookie":"oj_sess={t}; oj_csrf=tok1","X-CSRF-TOKEN":"tok1"}}"#);
        assert_eq!(g.verify("/me", "POST", "", &upper).unwrap()["id"], "7");
    }

    /// Bearer 无效但 cookie 有效 → cookie 兜底（不泄露哪条路失败）。
    #[test]
    fn invalid_bearer_falls_back_to_cookie() {
        let g = guard_cookie();
        let t = sign(&g, "7", &[], 60);
        let hdrs = format!(r#"{{"cookie":"oj_sess={t}"}}"#);
        assert_eq!(
            g.verify("/me", "GET", "Bearer nope", &hdrs).unwrap()["id"],
            "7"
        );
    }

    /// 匿名路径最短路：cookie 开启也不查会话/CSRF。
    #[test]
    fn anonymous_path_short_circuits_before_cookie() {
        let mut g = guard_cookie();
        g.anon = vec!["/public/**".into()];
        assert_eq!(
            g.verify("/public/x", "POST", "", "").unwrap(),
            serde_json::Value::Null
        );
    }

    extern "C" fn nl(_level: u8, _msg: RString) {}
    extern "C" fn nd(_topic: RString, _payload: RBytes) {}
    fn host() -> RArc<HostContext> {
        RArc::new(HostContext {
            log: nl,
            deliver: nd,
        })
    }

    #[test]
    fn init_rejects_bad_cfg_and_bad_alg_then_describes() {
        // init 门禁语义：坏 cfg JSON → 点名 oj-auth cfg；不支持的方法 → not supported。
        let Err(m) = std::result::Result::from(init(host(), RString::from("{bad json"))) else {
            panic!("bad cfg must fail")
        };
        assert!(m[..].contains("oj-auth cfg"), "{}", &m[..]);
        let Err(m) =
            std::result::Result::from(init(host(), RString::from(r#"{"signing_method":"RS256"}"#)))
        else {
            panic!("unsupported alg must fail")
        };
        assert!(m[..].contains("not supported"), "{}", &m[..]);
        // 合法 init（缺省 HS256）→ 自描述 descriptor。
        let d = std::result::Result::from(init(host(), RString::from(r#"{"jwt_secret":"k"}"#)))
            .unwrap();
        assert_eq!(&d.name[..], "auth");
    }

    #[test]
    fn hs384_and_hs512_signing_methods_accepted() {
        for alg in ["HS384", "HS512"] {
            assert!(
                Guard::new(&GuardCfg {
                    jwt_secret: "k".into(),
                    signing_method: alg.into(),
                    anonymous_paths: vec![],
                    cookie: CookieCfg::default(),
                })
                .is_ok()
            );
        }
    }

    /// 二次 init（换 cfg）不 panic、不 fail init、也不偷换守卫：OnceLock 已占 →
    /// 沿用首份 cfg（host.log warn 可观测）。before/after 取同一谓词，测试与
    /// 进程内其它 init 测试的先后顺序无关。
    #[test]
    fn second_init_with_different_cfg_keeps_first_guard() {
        let c1 = r#"{"jwt_secret":"k1","anonymous_paths":["/one"]}"#;
        let c2 = r#"{"jwt_secret":"k2","anonymous_paths":["/two"]}"#;
        let Ok(_) = std::result::Result::from(init(host(), RString::from(c1))) else {
            panic!("first init must succeed");
        };
        let before = GUARD.get().map(|g| g.is_anonymous("/one")).unwrap();
        let d = std::result::Result::from(init(host(), RString::from(c2))).unwrap();
        assert_eq!(&d.name[..], "auth");
        let after = GUARD.get().map(|g| g.is_anonymous("/one")).unwrap();
        assert_eq!(before, after, "守卫必须是首份（第二份 cfg 被忽略）");
    }
}
