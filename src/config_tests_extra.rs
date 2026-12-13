use super::base_server_yaml;
use crate::config::*;

#[test]
fn blob_flat_and_backends_coexist_is_ambiguous_error() {
    let dir = std::env::temp_dir().join(format!("ojcfgab-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
            dir.join("cfg.yaml"),
            "blob:\n  driver: s3\n  bucket: b\n  region: r\n  backends:\n    default:\n      driver: local\n",
        )
        .unwrap();
    let c = load_from(&dir, Some("cfg.yaml")).unwrap();
    let e = c.blob.expect("some").entries().err().unwrap_or_default();
    assert!(e.contains("mutually exclusive"), "{e}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn blob_flat_legacy_maps_to_default_entry() {
    let dir = std::env::temp_dir().join(format!("ojcfglg-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("cfg.yaml"),
        "blob:\n  driver: local\n  root: up2\n",
    )
    .unwrap();
    let c = load_from(&dir, Some("cfg.yaml")).unwrap();
    let entries = c.blob.expect("some").entries().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries["default"].root, "up2");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn blob_cfg_defaults_and_s3_parse() {
    let c = load_from(std::path::Path::new("/nonexistent"), None).unwrap();
    assert!(c.blob.is_none());
    assert_eq!(ServerCfg::default().max_upload_bytes, 10 * 1024 * 1024);
    assert_eq!(ServerCfg::default().logs_max_m, 100);
    assert_eq!(ServerCfg::default().logs_keep_files, 10);
    let dir = std::env::temp_dir().join(format!("ojcfgbl-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("cfg.yaml"),
        concat!(
            "blob:\n",
            "  driver: s3\n",
            "  endpoint: http://127.0.0.1:9000\n",
            "  bucket: app\n",
            "  region: us-east-1\n",
            "  access_key: minioadmin\n",
            "  secret_key: minioadmin\n",
            "  path_style: true\n",
            "server:\n  max_upload_bytes: 2048\n",
        ),
    )
    .unwrap();
    let c = load_from(&dir, Some("cfg.yaml")).unwrap();
    let b = c.blob.expect("some");
    assert_eq!(b.driver, "s3");
    assert_eq!(b.bucket.as_deref(), Some("app"));
    assert!(b.path_style);
    assert_eq!(c.server.max_upload_bytes, 2048);
    // 省缺字段走默认（直接断 Default；YAML 裸 `blob:` 是 null → None）
    let d = BlobCfg::default();
    assert_eq!((d.driver.as_str(), d.root.as_str()), ("local", "uploads"));
    assert!(!d.path_style && d.bucket.is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn es_cfg_defaults_and_parse() {
    // 未配置 → 空 map（es.* 报 "es not configured"）
    let c = load_from(std::path::Path::new("/nonexistent"), None).unwrap();
    assert!(c.es.is_empty());
    // 旧单对象写法 `es: { endpoint }` → 兼容包成 { default: { endpoint } }
    let dir = std::env::temp_dir().join(format!("ojcfge-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("cfg.yaml"),
        "es:\n  endpoint: http://127.0.0.1:9200/\n",
    )
    .unwrap();
    let c = load_from(&dir, Some("cfg.yaml")).unwrap();
    let e = c.es.get("default").expect("default profile");
    assert_eq!(e.endpoint, "http://127.0.0.1:9200/");
    // 命名多源 map 原样保留
    std::fs::write(
        dir.join("cfg.yaml"),
        "es:\n  default: { endpoint: http://a:9200 }\n  analytics: { endpoint: http://b:9200 }\n",
    )
    .unwrap();
    let c = load_from(&dir, Some("cfg.yaml")).unwrap();
    assert_eq!(c.es.get("default").unwrap().endpoint, "http://a:9200");
    assert_eq!(c.es.get("analytics").unwrap().endpoint, "http://b:9200");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn es_cfg_null_and_scalar_rejected() {
    // 显式 null → 空 map（与缺失等价，向后兼容「写了 es: 但没填值」）。
    let dir = std::env::temp_dir().join(format!("ojcfgn-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("cfg.yaml"), "es:\n  null\n").unwrap();
    let c = load_from(&dir, Some("cfg.yaml")).unwrap();
    assert!(c.es.is_empty(), "es: null must parse to empty map");
    // 标量（非对象） → 反序列化失败（不静默吞）。
    std::fs::write(dir.join("cfg.yaml"), "es: \"a-string\"\n").unwrap();
    assert!(
        load_from(&dir, Some("cfg.yaml")).is_err(),
        "es as scalar must be rejected"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn auth_cfg_defaults_and_none() {
    // auth 未配置 → None
    let c = load_from(std::path::Path::new("/nonexistent"), None).unwrap();
    assert!(c.auth.is_none());
    // auth: 存在但字段全省缺 → 各默认值
    let dir = std::env::temp_dir().join(format!("ojcfga-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("cfg.yaml"), "auth:\n  jwt_secret: s3cret\n").unwrap();
    let c = load_from(&dir, Some("cfg.yaml")).unwrap();
    let a = c.auth.expect("some");
    assert_eq!(a.jwt_secret, "s3cret");
    assert_eq!(a.signing_method, "HS256");
    assert_eq!(a.access_token_duration, "60s");
    assert_eq!(a.refresh_token_duration, "720h");
    assert!(a.anonymous_paths.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn oidc_section_and_tenant_anonymous_paths_parse() {
    let c: Config = serde_yaml::from_str(
        "oidc:\n\
             \x20 issuer: \"https://idp.example\"\n\
             \x20 private_key_path: \"config/oidc.pem\"\n\
             \x20 rp:\n\
             \x20   acme:\n\
             \x20     issuer: \"https://acme.example\"\n\
             \x20     client_id: \"cid\"\n\
             \x20     client_secret: \"sec\"\n\
             \x20 clients:\n\
             \x20   web:\n\
             \x20     secret: \"s2\"\n\
             \x20     redirect_uris: [\"http://x/cb\"]\n\
             \x20     tenant: \"acme\"\n\
             tenant:\n\
             \x20 enable: true\n\
             \x20 anonymous_paths: [\"/oidc/*\"]\n",
    )
    .unwrap();
    let o = c.oidc.as_ref().unwrap();
    assert_eq!(o.issuer, "https://idp.example");
    assert_eq!(o.rp["acme"].client_id, "cid");
    assert_eq!(o.rp["acme"].scope, "openid"); // 缺省 scope
    assert_eq!(o.clients["web"].redirect_uris[0], "http://x/cb");
    assert_eq!(
        c.tenant.anonymous_paths,
        vec![AnonPath::Plain("/oidc/*".into())]
    );
}

#[test]
fn anon_paths_accepts_string_and_object_forms() {
    // v0.1.23：条目可为字符串简写或对象形态（one_layer 确认）。
    let c: Config = serde_yaml::from_str(
        "auth:\n\
             \x20 jwt_secret: \"s\"\n\
             \x20 anonymous_paths:\n\
             \x20   - /auth/login\n\
             \x20   - path: \"/auth/oidc/*\"\n\
             \x20     one_layer: true\n\
             \x20   - path: \"/public/export/*\"\n",
    )
    .unwrap();
    let a = c.auth.as_ref().unwrap();
    assert_eq!(a.anonymous_paths.len(), 3);
    assert_eq!(a.anonymous_paths[0], AnonPath::Plain("/auth/login".into()));
    assert!(!a.anonymous_paths[0].one_layer());
    assert_eq!(a.anonymous_paths[1].path(), "/auth/oidc/*");
    assert!(a.anonymous_paths[1].one_layer());
    // 对象形态缺省 one_layer → false（等同未确认）。
    assert!(!a.anonymous_paths[2].one_layer());
    // 消费侧归一：两种形态都给同一份字符串列表（插件 cfg / Pipeline 用）。
    assert_eq!(
        anon_paths(&a.anonymous_paths),
        vec!["/auth/login", "/auth/oidc/*", "/public/export/*"]
    );
    assert!(validate_anon_paths(&c).is_ok());
}

#[test]
fn one_layer_on_non_tail_wildcard_fails_fast() {
    // 标在无尾 "/*" 的条目上是无效标记（WARN 本就不会点名它）→ 装配期报错。
    let c: Config = serde_yaml::from_str(
        "tenant:\n\
             \x20 enable: true\n\
             \x20 anonymous_paths:\n\
             \x20   - { path: \"/health\", one_layer: true }\n",
    )
    .unwrap();
    let err = validate_anon_paths(&c).unwrap_err();
    assert!(err.contains("/health"), "{err}");
    assert!(err.contains("one_layer"), "{err}");
}

#[test]
fn one_layer_tail_check_is_segment_wise_like_the_matcher() {
    // 评审 P2-2：校验用段级口径（末段 == "*"）与匹配层「忽略空段」对齐——
    // `/x/*/` 在运行期就是严格一层，标 one_layer 合法（此前裸后缀口径会误拒）。
    let c: Config = serde_yaml::from_str(
        "tenant:\n\
             \x20 enable: true\n\
             \x20 anonymous_paths:\n\
             \x20   - { path: \"/idp/*/\", one_layer: true }\n\
             \x20   - { path: \"/a//*\", one_layer: true }\n",
    )
    .unwrap();
    assert!(validate_anon_paths(&c).is_ok());
    // 末段不是 "*" 的仍然拒。
    let bad: Config = serde_yaml::from_str(
        "auth:\n\
             \x20 jwt_secret: \"s\"\n\
             \x20 anonymous_paths:\n\
             \x20   - { path: \"/a/**\", one_layer: true }\n",
    )
    .unwrap();
    assert!(validate_anon_paths(&bad).unwrap_err().contains("/a/**"));
}

#[test]
fn anon_path_object_unknown_key_and_missing_path_fail_loud() {
    // 评审 P2-4：untagged 会把 `one_layr` 静默吃成 one_layer=false（用户以为已消音）——
    // 手写 Deserialize 后未知键直接报错，并给出合法形态。
    let err = serde_yaml::from_str::<Config>(
        "auth:\n\
             \x20 jwt_secret: \"s\"\n\
             \x20 anonymous_paths:\n\
             \x20   - { path: \"/idp/*\", one_layr: true }\n",
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("one_layr"), "{err}");
    assert!(err.contains("one_layer"), "{err}");

    // 对象形态缺 path → 报错（untagged 时代会退化成模糊的 did-not-match-any-variant）。
    let err = serde_yaml::from_str::<Config>(
        "tenant:\n\
             \x20 enable: true\n\
             \x20 anonymous_paths:\n\
             \x20   - { one_layer: true }\n",
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("path"), "{err}");

    // 值类型写错（one_layer 给字符串）也要有人话报错。
    let err = serde_yaml::from_str::<Config>(
        "tenant:\n\
             \x20 enable: true\n\
             \x20 anonymous_paths:\n\
             \x20   - { path: \"/idp/*\", one_layer: \"yes\" }\n",
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("one_layer") || err.contains("boolean"),
        "{err}"
    );
}

#[test]
fn oidc_section_absent_is_none_and_tenant_anon_defaults_empty() {
    let c: Config = serde_yaml::from_str("tenant:\n  enable: true\n").unwrap();
    assert!(c.oidc.is_none());
    assert!(c.tenant.anonymous_paths.is_empty());
}

#[test]
fn duration_hours_and_days() {
    assert_eq!(parse_duration("720h").unwrap().as_secs(), 2_592_000);
    assert_eq!(parse_duration("2d").unwrap().as_secs(), 172_800);
}

#[test]
fn bad_yaml_errors() {
    let dir = std::env::temp_dir().join(format!("ojcfgbad-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("cfg.yaml"), "server: [broken").unwrap();
    assert!(load_from(&dir, Some("cfg.yaml")).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// `smtp:` 段（mail 轴，spec 2026-09-15）：**一段两用**——整段序列化交给 `oj-mail`
/// 插件（含凭据）建 transport；宿主另只吸收非密钥面（`MailConfig::from_value`）。
/// 断言重点是「过线的 JSON 形态」：空字段必须**不出现**（`null` 会让插件的强类型
/// `Deserialize` 直接报错），凭据/白名单/并发参数原样带过去。
#[test]
fn smtp_section_parses_profiles_and_serializes_for_plugin() {
    let dir = std::env::temp_dir().join(format!("ojcfgsmtp-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("cfg.yaml"),
        concat!(
            "smtp:\n",
            "  workers: 2\n",
            "  queue_capacity: 8\n",
            "  default:\n",
            "    host: smtp.example.com\n",
            "    port: 465\n",
            "    tls: tls\n",
            "    mechanism: login\n",
            "    user: api@x.com\n",
            "    pass: SECRET\n",
            "    timeout: 30\n",
            "    allowed_from: [noreply@x.com]\n",
            "    allowed_recipients: [\"@x.com\", \"@partner.com\"]\n",
            "  oauth:\n",
            "    host: smtp.other.com\n",
            "    port: 587\n",
            "    tls: starttls\n",
            "    mechanism: xoauth2\n",
            "    user: api@y.com\n",
            "    xoauth2: { access_token: \"ya29.TOKEN\" }\n",
            "    allowed_from: [alert@y.com]\n",
            "    allowed_recipients: [\"@y.com\"]\n",
            "  mock:\n",
            "    host: localhost\n",
            "    port: 25\n",
            "    tls: none\n",
            "    allow_none_tls: true\n",
            "    mechanism: login\n",
            "    file_transport: /tmp/oj-mail-eml\n",
            "    allowed_from: [noreply@x.com]\n",
            "    allowed_recipients: [\"@x.com\"]\n",
        ),
    )
    .unwrap();
    let c = load_from(&dir, Some("cfg.yaml")).unwrap();
    let s = c.smtp.expect("smtp 段存在");
    assert_eq!((s.workers, s.queue_capacity), (Some(2), Some(8)));
    assert_eq!(s.profiles.len(), 3);
    let d = &s.profiles["default"];
    assert_eq!(d.host.as_deref(), Some("smtp.example.com"));
    assert_eq!(d.port, Some(465));
    assert_eq!(d.tls.as_deref(), Some("tls"));
    assert_eq!(d.allow_none_tls, None); // 未写 = 默认拒绝（插件侧 fail-closed）
    assert_eq!(d.mechanism.as_deref(), Some("login"));
    assert_eq!(d.user.as_deref(), Some("api@x.com"));
    assert_eq!(d.pass.as_deref(), Some("SECRET"));
    assert_eq!(d.timeout, Some(30));
    assert_eq!(d.allowed_from, vec!["noreply@x.com".to_string()]);
    assert_eq!(
        d.allowed_recipients,
        vec!["@x.com".to_string(), "@partner.com".to_string()]
    );
    assert!(d.xoauth2.is_none() && d.file_transport.is_none());
    let o = &s.profiles["oauth"];
    assert_eq!(
        o.xoauth2.as_ref().and_then(|x| x.access_token.as_deref()),
        Some("ya29.TOKEN")
    );
    assert!(o.xoauth2.as_ref().unwrap().refresh_token.is_none());
    let m = &s.profiles["mock"];
    assert_eq!(m.file_transport.as_deref(), Some("/tmp/oj-mail-eml"));
    assert_eq!(m.allow_none_tls, Some(true));

    // 过线 JSON（= 给插件的 cfg）：键名与插件 schema 一致（workers/queue_capacity +
    // 每个 profile 一个键），空字段省略而非 null。
    let j = serde_json::to_value(&s).unwrap();
    assert_eq!(j["workers"], 2);
    assert_eq!(j["queue_capacity"], 8);
    assert_eq!(j["default"]["host"], "smtp.example.com");
    assert_eq!(j["default"]["pass"], "SECRET");
    assert_eq!(j["default"]["timeout"], 30);
    assert_eq!(j["mock"]["file_transport"], "/tmp/oj-mail-eml");
    assert_eq!(j["mock"]["allow_none_tls"], true);
    assert!(j["mock"].get("user").is_none(), "{j}");
    assert!(j["mock"].get("pass").is_none(), "{j}");
    assert!(j["default"].get("allow_none_tls").is_none(), "{j}");
    assert!(j["default"].get("file_transport").is_none(), "{j}");
    assert!(j["oauth"]["xoauth2"].get("refresh_token").is_none(), "{j}");
    // `allowed_*` 属宿主校验面（插件忽略未知字段），但**必须在同一份过线 JSON 里**
    // ——宿主与插件的配置面同源（`MailConfig::from_value` 吃同一份），否则两边分叉。
    assert_eq!(j["default"]["allowed_from"][0], "noreply@x.com");
    assert_eq!(j["default"]["allowed_recipients"][1], "@partner.com");

    // 形态错误在**装配期**暴露（不静默变成「无白名单」）：port 非数字 / 段非映射。
    std::fs::write(
        dir.join("bad.yaml"),
        "smtp:\n  default:\n    host: h\n    port: not-a-number\n",
    )
    .unwrap();
    assert!(load_from(&dir, Some("bad.yaml")).is_err());
    assert!(serde_yaml::from_str::<Config>("smtp: [1, 2]\n").is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// smtp 段缺省 → None（`mail.*` 报未配置）；空段 `smtp: {}` → Some（零 profile，
/// 装配层按「空 cfg」处理为未配置）。
#[test]
fn smtp_section_absent_is_none_and_empty_is_some() {
    let c = load_from(std::path::Path::new("/nonexistent"), None).unwrap();
    assert!(c.smtp.is_none());
    let c: Config = serde_yaml::from_str("smtp: {}\n").unwrap();
    let s = c.smtp.expect("段存在");
    assert!(s.profiles.is_empty());
    assert_eq!(serde_json::to_value(&s).unwrap().to_string(), "{}");
}

#[test]
fn broker_cfg_defaults_and_parse() {
    // 未配置 → 空 map（退化为进程内 Bus）
    let c = load_from(std::path::Path::new("/nonexistent"), None).unwrap();
    assert!(c.broker.is_empty());
    // 旧单对象写法 `broker: { kind: kafka }` → 兼容包成 { default: { kind: kafka } }
    let dir = std::env::temp_dir().join(format!("ojcfgbr-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
            dir.join("cfg.yaml"),
            "broker:\n  kind: kafka\n  brokers: [127.0.0.1:9092, k2:9092]\n  topic_prefix: ev\n  group: g1\n",
        )
        .unwrap();
    let c = load_from(&dir, Some("cfg.yaml")).unwrap();
    let b = c.broker.get("default").expect("default profile");
    assert_eq!(b.kind, "kafka");
    assert_eq!(b.brokers, vec!["127.0.0.1:9092", "k2:9092"]);
    assert_eq!(b.topic_prefix.as_deref(), Some("ev"));
    assert_eq!(b.group.as_deref(), Some("g1"));
    assert!(b.url.is_none());
    // 命名多源 map 原样保留
    std::fs::write(
        dir.join("cfg.yaml"),
        "broker:\n  default: { kind: local }\n  prod: { kind: kafka, brokers: [k:9092] }\n",
    )
    .unwrap();
    let c = load_from(&dir, Some("cfg.yaml")).unwrap();
    assert_eq!(c.broker.get("default").unwrap().kind, "local");
    assert_eq!(c.broker.get("prod").unwrap().kind, "kafka");
    // 空段缺省
    let d = BrokerCfg::default();
    assert_eq!(d.kind, "");
    assert!(
        d.brokers.is_empty() && d.url.is_none() && d.group.is_none() && d.topic_prefix.is_none()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn find_path_explicit_and_search() {
    // 显式 -c：存在 → Some（绝对/相对均可），缺失 → Err。
    let dir = std::env::temp_dir().join(format!("oj-findpath-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = dir.join("c.yaml");
    std::fs::write(
        &cfg,
        "server: { port: 1 }
",
    )
    .unwrap();
    assert_eq!(
        find_path(Some(cfg.to_str().unwrap())).unwrap(),
        Some(cfg.clone())
    );
    assert!(find_path(Some(dir.join("none.yaml").to_str().unwrap())).is_err());
    // 未找到：返回值合法（None 或某处命中——不假定测试机 HOME 状态）。
    let _ = find_path(None).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// v0.1.122 B10：anon 条目落保留段（`_platform`/`_system`/`_lifecycle`/`tasks`）
/// → 装配期 Err 点名——这些面各有独立验签通道（reload / tasks API / WS / 平台
/// 特权面），admit 短路对它们不生效，声明即「让配置撒谎」。
/// `auth` 段**不在**黑名单（Task 6 Ruling）：业务登录端点（/auth/login 等）走
/// admit，匿名声明是既有合法用法（sample/config.yaml 同款）——误列会让全部
/// 存量部署启动即拒。
#[test]
fn anon_paths_reserved_prefix_rejected() {
    let mk = |entries: &str| -> Config {
        serde_yaml::from_str(&format!(
            "auth:\n  jwt_secret: \"s\"\n  anonymous_paths:\n{entries}"
        ))
        .unwrap()
    };
    for (entry, seg) in [
        ("    - \"/_system/**\"", "_system"),
        ("    - \"/_platform/**\"", "_platform"),
        ("    - \"/_lifecycle/x\"", "_lifecycle"),
        ("    - \"/tasks/*\"", "tasks"),
    ] {
        let c = mk(entry);
        let err = validate_anon_paths(&c).unwrap_err();
        assert!(err.contains("anonymous path"), "{err}");
        assert!(err.contains(seg), "{err}");
        assert!(err.contains("denied"), "{err}");
    }
    // 对照（裁决钉）：/auth/* 不在黑名单——登录端点的既有合法匿名形态。
    let ok = mk("    - \"/auth/login\"\n    - \"/auth/refresh\"\n");
    assert!(validate_anon_paths(&ok).is_ok());
}

/// work 段（v0.1.149 P0）：部分覆盖未提及键取默认；段缺席全默认。
#[test]
fn work_cfg_defaults_and_override() {
    // Given: base_yaml 追加 work 段，仅覆盖 max_workers
    // When: 反序列化 Config
    // Then: max_workers=3，其余键 == WorkCfg::default() 对应值
    let c: Config = serde_yaml::from_str(&base_server_yaml("work:\n  max_workers: 3\n")).unwrap();
    assert_eq!(c.work.max_workers, 3);
    assert_eq!(c.work.budget_ms, 30_000);
    assert_eq!(c.work.max_message_bytes, 128 * 1024 * 1024);
    assert_eq!(c.work.max_slab_bytes, 256 * 1024 * 1024);
    assert_eq!(c.work.idle_ttl_secs, 300);

    // Given: base_yaml 不含 work 段
    // When: 反序列化 Config
    // Then: 整段 == WorkCfg::default()
    let c2: Config = serde_yaml::from_str(&base_server_yaml("")).unwrap();
    assert_eq!(c2.work, WorkCfg::default());
}

/// v0.2.0 ServerCfg 新增监督者参数：缺省 1 / 30s / 60s；worker_processes=0 取可用并行度。
#[test]
fn given_server_knobs_when_absent_or_zero_then_defaults_and_effective_workers() {
    // Given: 不含新键的 server 段
    let c: Config = serde_yaml::from_str(&base_server_yaml("")).unwrap();
    // When / Then: 默认值
    assert_eq!(c.server.worker_processes, 1);
    assert_eq!(c.server.drain_timeout, 30);
    assert_eq!(c.server.rollout_timeout, 60);
    assert_eq!(c.server.effective_worker_processes(), 1);

    // Given: worker_processes: 0
    let c0: Config = serde_yaml::from_str(&base_server_yaml("  worker_processes: 0\n")).unwrap();
    // When / Then: 解析为可用 CPU 数（至少 1）
    assert!(c0.server.effective_worker_processes() >= 1);
}
