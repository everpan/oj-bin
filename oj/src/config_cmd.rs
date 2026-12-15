//! `oj config init` / `oj config export`：DSN 配置表的离线初始化与备份导出。

use std::path::{Path, PathBuf};

use only_js::bridge::DbBackendRegistry;
use only_js::config::load_with_extra;
use serde_json::{Value, json};

use crate::config_store::{ConfigStore, LOCAL_ONLY_SECTIONS};

pub struct ConfigInitArgs {
    pub dsn: String,
    pub dry_run: bool,
    pub from: Option<PathBuf>,
    pub config_dir: Option<PathBuf>,
}

pub struct ConfigExportArgs {
    pub dsn: String,
    pub include_pending: bool,
    pub output: Option<PathBuf>,
}

pub fn planned_sections(top: &Value) -> (Vec<String>, Vec<String>) {
    let mut planned = Vec::new();
    let mut skipped = Vec::new();
    if let Some(obj) = top.as_object() {
        for k in obj.keys() {
            if LOCAL_ONLY_SECTIONS.contains(&k.as_str()) {
                skipped.push(k.clone());
            } else {
                planned.push(k.clone());
            }
        }
    }
    (planned, skipped)
}

fn resolve_dir(cli: Option<&Path>) -> PathBuf {
    cli.map(Path::to_path_buf)
        .or_else(|| std::env::var_os("OJ_CONFIG_DIR").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub async fn run_init(args: ConfigInitArgs) -> Result<Value, String> {
    let dir = resolve_dir(args.config_dir.as_deref());
    // 无 `--from`：直接用内置最小配置初始化（server host/port），不依赖盘上任何
    // 配置文件；`--from <file>` 仍可导入既有 yaml 全量段。
    let (top, source) = match &args.from {
        Some(p) => {
            let loaded =
                load_with_extra(p, &dir).map_err(|e| format!("load {}: {e}", p.display()))?;
            (loaded.top, p.display().to_string())
        }
        None => (builtin_minimal_doc(), "<built-in minimal>".to_string()),
    };
    let (sections, skipped) = planned_sections(&top);
    if sections.is_empty() {
        return Err("no importable sections after excluding local-only keys".into());
    }
    if args.dry_run {
        return Ok(json!({
            "dry_run": true,
            "source": source,
            "sections": sections,
            "skipped": skipped,
        }));
    }
    let registry = DbBackendRegistry::builtin();
    let store = ConfigStore::connect(&registry, &args.dsn, &dir).await?;
    store.ensure_schema().await?;
    let inserted = store.import_if_empty(&top, None, "cli").await?;
    if inserted > 0 {
        // CLI 离线导入同样落服务端审计（generation=0：引导期无 supervisor 代际）。
        // best-effort：落痕失败不回滚已导入的配置，只打 warn。
        if let Err(e) = store
            .insert_audit(crate::config_store::AuditRow {
                actor: "cli".into(),
                action: "import".into(),
                sections: sections.clone(),
                generation: 0,
                sha256_before: None,
                sha256_after: Some(crate::config_policy::redacted_sha256(&top)),
                patch: Some(crate::config_policy::redact_config(&top).doc),
            })
            .await
        {
            tracing::warn!("config audit insert failed: {e}");
        }
    }
    Ok(json!({
        "dry_run": false,
        "inserted": inserted,
        "sections": sections,
        "skipped": skipped,
    }))
}

/// 内置最小配置（v0.2.0）：能引导 DSN 模式启动的必要字段——挂载/业务段由
/// 运维经 `_system/config` 或 CLI 追加。
fn builtin_minimal_doc() -> Value {
    // 证书路径采用仓库约定布局（config/ 下）；部署机无此布局时经 `_system/config`
    // PUT 或 config.yaml 导入覆盖。证书门禁强制（v0.1.139）：缺路径拒绝启动。
    json!({
        "server": {
            "host": "127.0.0.1",
            "port": 9778,
            "public_key_path": "./config/public.pem",
            "certificate_path": "./config/cert.jws"
        },
        "db": {"default": "sqlite://./data/oj.sqlite"}
    })
}

pub async fn run_export(args: ConfigExportArgs) -> Result<String, String> {
    let dir = resolve_dir(None);
    let registry = DbBackendRegistry::builtin();
    let store = ConfigStore::connect(&registry, &args.dsn, &dir).await?;
    let snap = store.snapshot().await?;
    let doc = if args.include_pending && !snap.pending.is_null() {
        let mut merged = snap.active;
        if let (Some(base), Some(pend)) = (merged.as_object_mut(), snap.pending.as_object()) {
            for (k, v) in pend {
                if v.is_null() {
                    base.remove(k);
                } else {
                    base.insert(k.clone(), v.clone());
                }
            }
        }
        merged
    } else {
        snap.active
    };
    let text = serde_json::to_string_pretty(&doc).map_err(|e| format!("encode doc: {e}"))?;
    if let Some(out) = args.output {
        std::fs::write(&out, &text).map_err(|e| format!("write {}: {e}", out.display()))?;
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use only_js::bridge::DbBackendRegistry;

    struct TmpDir(PathBuf);
    impl TmpDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("oj-cmd-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn given_no_file_when_config_init_then_builtin_minimal_imported() {
        // Given: 空 SQLite DSN，目录里没有任何配置文件
        let tmp = TmpDir::new("minimal");
        let dsn = format!("sqlite://{}", tmp.0.join("cfg.db").display());

        // When: 无 --from 执行 init（dry-run 只读，再真初始化）
        let dry = run_init(ConfigInitArgs {
            dsn: dsn.clone(),
            dry_run: true,
            from: None,
            config_dir: Some(tmp.0.clone()),
        })
        .await
        .unwrap();
        let out = run_init(ConfigInitArgs {
            dsn: dsn.clone(),
            dry_run: false,
            from: None,
            config_dir: Some(tmp.0.clone()),
        })
        .await
        .unwrap();

        // Then: 计划段为内置最小（server+db）；dry-run 不建表，真跑写入可启动的最小文档
        assert_eq!(dry["dry_run"], true);
        assert_eq!(dry["sections"], json!(["server", "db"]));
        assert_eq!(dry["source"], "<built-in minimal>");
        assert!(out["inserted"].as_i64().unwrap_or(0) > 0, "{out}");
        let registry = DbBackendRegistry::builtin();
        let store = crate::config_store::ConfigStore::connect(&registry, &dsn, &tmp.0)
            .await
            .unwrap();
        let doc = store
            .load_active_doc()
            .await
            .expect("table created and doc active")
            .expect("active doc present after init");
        assert_eq!(doc["server"]["port"], json!(9778));
        assert!(doc["db"]["default"].as_str().is_some());

        // Then: CLI 导入同样落服务端审计（action=import，patch 脱敏入库）
        let rows = store.query_audit(10).await.unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["action"], "import");
        assert_eq!(rows[0]["actor"], "cli");
        assert_eq!(rows[0]["generation"], "0");
        assert_eq!(rows[0]["patch"]["server"]["port"], json!(9778));
        assert!(rows[0]["sha256_after"].is_string());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn given_imported_config_when_config_export_then_stored_doc_round_trips() {
        // Given: 经 --from 导入的既有 yaml 配置
        let tmp = TmpDir::new("export");
        let yaml = tmp.0.join("config.yaml");
        std::fs::write(
            &yaml,
            "vars:\n  MARK: v1\nmounts:\n  - prefix: /v1/api\n    api: ./api\n",
        )
        .unwrap();
        let dsn = format!("sqlite://{}", tmp.0.join("cfg.db").display());
        run_init(ConfigInitArgs {
            dsn: dsn.clone(),
            dry_run: false,
            from: Some(yaml),
            config_dir: Some(tmp.0.clone()),
        })
        .await
        .unwrap();

        // When: 导出 active 文档
        let exported = run_export(ConfigExportArgs {
            dsn,
            include_pending: false,
            output: None,
        })
        .await
        .unwrap();
        let doc: Value = serde_json::from_str(&exported).unwrap();

        // Then: 业务段原样往返，本机段未入库
        assert_eq!(doc["vars"]["MARK"], "v1");
        assert!(doc.get("mounts").is_none());
    }
}
