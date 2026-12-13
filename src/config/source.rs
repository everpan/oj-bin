//! `--config` 双形态（v0.2.0）：YAML 文件路径或 `_oj_config` 所在库 DSN 的判定与装载。

use std::path::{Path, PathBuf};

use super::{Config, LoadedConfig, detect_legacy_server_keys, validate_mounts};

/// `--config` 来源：YAML 文件或 `_oj_config` 所在库的 DSN。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigSource {
    File(PathBuf),
    Dsn { url: String, config_dir: PathBuf },
}

/// 按序判定 `--config`：已存在常规文件 → YAML；缺失的 `.yaml`/`.yml` 或路径 → 报错；
/// 已知 db scheme（含插件 mysql/pg/jdbc）→ DSN；其余 → 报错。
pub fn resolve_config_source(
    raw: &str,
    cli_config_dir: Option<&Path>,
) -> Result<ConfigSource, String> {
    let p = Path::new(raw);
    if p.is_file() {
        return Ok(ConfigSource::File(p.to_path_buf()));
    }
    let is_yaml_ext = p
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("yaml") || e.eq_ignore_ascii_case("yml"));
    if is_yaml_ext || (raw.contains('/') && !raw.contains("://")) {
        return Err(format!("config file not found: {}", p.display()));
    }
    // 内置 sqlite/memory + 第一方插件 scheme（连接时再经 DbBackendRegistry 精确匹配）。
    let mut schemes: Vec<String> =
        crate::bridge::db_backend::DbBackendRegistry::builtin().schemes();
    for extra in ["mysql://", "postgres://", "postgresql://", "jdbc:"] {
        if !schemes.iter().any(|s| s == extra) {
            schemes.push(extra.to_string());
        }
    }
    if schemes.iter().any(|s| raw.starts_with(s.as_str())) {
        let config_dir = match cli_config_dir {
            Some(d) => d.to_path_buf(),
            None => match std::env::var_os("OJ_CONFIG_DIR").filter(|v| !v.is_empty()) {
                Some(v) => PathBuf::from(v),
                None => std::env::current_dir()
                    .map_err(|e| format!("resolve cwd for config_dir: {e}"))?,
            },
        };
        return Ok(ConfigSource::Dsn {
            url: raw.to_string(),
            config_dir,
        });
    }
    Err("config must be an existing YAML file or a supported DB DSN".into())
}

/// 从 YAML Value 树装载配置（文件与 `_oj_config` 表共用）：密封值在 Value 层解密后
/// **回经文本**反序列化，保留 YAML 裸标量语义（`vars: {PORT: 3000}` → `"3000"`）。
pub fn load_cfg_from_doc(
    doc: &serde_yaml::Value,
    config_dir: &Path,
    label: &str,
) -> Result<LoadedConfig, String> {
    let mut value = doc.clone();
    let plain = if crate::secret::has_sealed(&value) {
        let cfg_path = value
            .get("secrets")
            .and_then(|s| s.get("private_key_path"))
            .and_then(|v| v.as_str());
        let key = crate::secret::load_private_key(cfg_path, config_dir)
            .map_err(|e| format!("{label}: config has ENC[...] sealed values but {e}"))?;
        crate::secret::decrypt_tree(&mut value, &key).map_err(|e| format!("{label}: {e}"))?;
        serde_yaml::to_string(&value)
            .map_err(|e| format!("{label}: re-serialize after decrypt: {e}"))?
    } else {
        serde_yaml::to_string(&value).map_err(|e| format!("{label}: serialize config doc: {e}"))?
    };
    detect_legacy_server_keys(&value).map_err(|e| format!("{label}: {e}"))?;
    let config: Config = serde_yaml::from_str(&plain).map_err(|e| format!("parse {label}: {e}"))?;
    validate_mounts(&config.mounts).map_err(|e| format!("{label}: {e}"))?;
    let top = serde_json::to_value(&value).map_err(|e| format!("{label}: top sections: {e}"))?;
    Ok(LoadedConfig { config, top })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::load_with_extra;

    #[test]
    fn given_existing_yaml_file_when_resolve_then_file_mode_with_parent_dir() {
        // Given: 一个已存在的 config.yaml（内容含 :// 也不误判为 DSN）
        let dir = std::env::temp_dir().join(format!("oj-cfgsrc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.yaml");
        std::fs::write(&file, "db: {default: 'sqlite://x.db'}\n").unwrap();

        // When: 解析已存在文件与不存在的 yaml 路径
        let src = resolve_config_source(&file.to_string_lossy(), None);
        let missing = resolve_config_source(&dir.join("missing.yaml").to_string_lossy(), None);

        // Then: 已存在文件返回 File，缺失 yaml 明确报错
        assert!(matches!(src, Ok(ConfigSource::File(ref p)) if p == &file));
        assert!(missing.is_err(), "missing yaml must not fall back to DSN");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn given_sqlite_or_mysql_dsn_when_resolve_then_dsn_mode_with_dir_precedence() {
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cwd = std::env::current_dir().unwrap();

        // Given: 未设 CLI 与 env
        unsafe { std::env::remove_var("OJ_CONFIG_DIR") };
        // When / Then: 回落 CWD，支持内置与插件 scheme
        for dsn in [
            "sqlite://cfg.db",
            "mysql://root:pw@127.0.0.1/app",
            "postgres://u:p@h/app",
            "jdbc:dm://h:5236",
        ] {
            match resolve_config_source(dsn, None).unwrap() {
                ConfigSource::Dsn { url, config_dir } => {
                    assert_eq!(url, dsn);
                    assert_eq!(config_dir, cwd);
                }
                other => panic!("expected Dsn, got {other:?}"),
            }
        }
        assert!(resolve_config_source("redis://h:6379/0", None).is_err());

        // Given: 仅设 OJ_CONFIG_DIR
        unsafe { std::env::set_var("OJ_CONFIG_DIR", "/tmp/oj-env-cfg") };
        // When / Then: 取 env
        assert!(matches!(
            resolve_config_source("sqlite:cfg.db", None).unwrap(),
            ConfigSource::Dsn { config_dir, .. } if config_dir == Path::new("/tmp/oj-env-cfg")
        ));

        // Given: CLI --config-dir 同时给出
        // When / Then: CLI 优先
        assert!(matches!(
            resolve_config_source("sqlite:cfg.db", Some(Path::new("/tmp/oj-cli-cfg"))).unwrap(),
            ConfigSource::Dsn { config_dir, .. } if config_dir == Path::new("/tmp/oj-cli-cfg")
        ));
        unsafe { std::env::remove_var("OJ_CONFIG_DIR") };
    }

    #[test]
    fn given_numeric_var_in_doc_when_load_cfg_from_doc_then_scalar_matches_yaml_text() {
        // Given: 含数字 vars 的 YAML 文档
        let yaml = "vars:\n  PORT: 3000\nserver:\n  port: 9778\n";
        let doc: serde_yaml::Value = serde_yaml::from_str(yaml).unwrap();
        let dir = std::env::temp_dir();

        // When: 分别经 load_cfg_from_doc 与文件 load_with_extra 装载
        let from_doc = load_cfg_from_doc(&doc, &dir, "test-doc").unwrap();
        let f = dir.join(format!("oj-load-doc-{}.yaml", std::process::id()));
        std::fs::write(&f, yaml).unwrap();
        let from_file = load_with_extra(&f, &dir).unwrap();
        let _ = std::fs::remove_file(&f);

        // Then: typed 配置与顶层 JSON 完全一致，数字裸标量按字符串读出
        assert_eq!(from_doc.top, from_file.top);
        assert_eq!(
            from_doc.config.vars.get("PORT").map(String::as_str),
            Some("3000")
        );
    }
}
