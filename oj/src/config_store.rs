//! `_oj_config` 表存储：生效（`value_json`）与暂存（`pending_json` + `rollout_id` CAS）分离。

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use only_js::bridge::DataAccessor;
use only_js::bridge::db_backend::DbBackendRegistry;
use only_js::bridge::db_error::BridgeError;
use only_js::bridge::dialect_caps::PlaceholderStyle;
use only_js::config::load_cfg_from_doc;
use serde_json::{Map, Value};

pub const CONFIG_TABLE: &str = "_oj_config";
/// 服务端配置审计流水（v0.2.3）：写动词落痕，页面侧审计降级为兼容层。
pub const AUDIT_TABLE: &str = "_oj_config_audit";

/// 一条审计流水。`patch` 必须已脱敏（调用方过 `config_policy::redact_config`）——
/// store 不做内容策略，审计表绝不成为第二个明文密钥库。
pub struct AuditRow {
    pub actor: String,
    pub action: String,
    pub sections: Vec<String>,
    pub generation: u64,
    pub sha256_before: Option<String>,
    pub sha256_after: Option<String>,
    pub patch: Option<Value>,
}
/// 仅允许本机 YAML 持有、禁止入库或被表配置改写的段。
/// `platform` 已移出本名单、转为常规表管理段（用户裁定 2026-12-16：web 表单
/// 可增加与修改；特权面拓扑由 superadmin 会话在线维护，首次引导仍由本机 yaml 播种，
/// 老站点升级由 supervisor 启动期自播种兜底——见 supervisor boot seed_platform_if_absent）。
pub const LOCAL_ONLY_SECTIONS: &[&str] = &["fs", "secrets", "plugins_dir", "mounts"];

/// 严格缺表判定：vendor_code（MySQL 1146 / PG 42P01 / ODBC 42S02 / 达梦 -2106）
/// 或 SQLite 明确消息；绝不按宽泛的 `category == Syntax` 猜测。
/// snapshot 读错误归类：缺表 → `missing-table:` 前缀（多方言 vendor_code 精确 +
/// SQLite 原串兜底），供 supervisor 首启 ensure_schema 判定（评审 #6：仅 SQLite
/// 字符串匹配使非 SQLite 首启自动建表失效）。
fn classify_read_err(e: &(dyn std::error::Error + Send + Sync + 'static)) -> String {
    let missing = e
        .downcast_ref::<BridgeError>()
        .is_some_and(is_missing_table)
        || e.to_string().contains("no such table");
    if missing {
        format!("missing-table: {e}")
    } else {
        format!("read {CONFIG_TABLE}: {e}")
    }
}

pub fn is_missing_table(err: &BridgeError) -> bool {
    match err.data.get("vendor_code") {
        Some(Value::Number(n)) if n.as_i64() == Some(1146) || n.as_i64() == Some(-2106) => {
            return true;
        }
        Some(Value::String(s)) if s == "42S02" || s == "42P01" => return true,
        _ => {}
    }
    err.message.contains("no such table")
}

#[derive(Debug, Clone)]
pub struct StoreSnapshot {
    pub active: Value,
    pub pending: Value,
    pub rollout_id: Option<String>,
}

pub struct ConfigStore {
    accessor: Arc<dyn DataAccessor>,
}

impl ConfigStore {
    pub async fn connect(
        registry: &DbBackendRegistry,
        dsn: &str,
        config_dir: &Path,
    ) -> Result<Self, String> {
        let accessor = registry
            .connect(dsn, config_dir)
            .await
            .map_err(|e| format!("connect config dsn '{}': {e}", only_js::secret::redact(dsn)))?;
        Ok(Self { accessor })
    }

    pub fn accessor(&self) -> Arc<dyn DataAccessor> {
        self.accessor.clone()
    }

    pub async fn ensure_schema(&self) -> Result<(), String> {
        let ddl = format!(
            "CREATE TABLE IF NOT EXISTS {CONFIG_TABLE} (             section VARCHAR(128) PRIMARY KEY,              value_json TEXT NULL,              pending_json TEXT NULL,              rollout_id VARCHAR(64) NULL,              updated_at VARCHAR(32) NOT NULL,              updated_by VARCHAR(128) NOT NULL)"
        );
        self.accessor
            .exec(&ddl)
            .await
            .map_err(|e| format!("ensure {CONFIG_TABLE}: {e}"))?;
        let audit_ddl = format!(
            "CREATE TABLE IF NOT EXISTS {AUDIT_TABLE} (             id VARCHAR(64) PRIMARY KEY,             ts VARCHAR(32) NOT NULL,             actor VARCHAR(128) NOT NULL,             action VARCHAR(32) NOT NULL,             sections TEXT NOT NULL,             generation VARCHAR(32) NOT NULL,             sha256_before VARCHAR(64) NULL,             sha256_after VARCHAR(64) NULL,             patch_json TEXT NULL)"
        );
        self.accessor
            .exec(&audit_ddl)
            .await
            .map_err(|e| format!("ensure {AUDIT_TABLE}: {e}"))?;
        Ok(())
    }

    pub async fn load_active_doc(&self) -> Result<Option<Value>, String> {
        let snap = self.snapshot().await?;
        if snap.active.as_object().is_some_and(|m| m.is_empty()) && snap.rollout_id.is_none() {
            let n = self.row_count().await?;
            if n == 0 {
                return Ok(None);
            }
        }
        Ok(Some(snap.active))
    }

    /// 全量快照：已提交 `active` + 叠加未提交暂存的 `effective` 视图由 `pending` 单独给出。
    pub async fn snapshot(&self) -> Result<StoreSnapshot, String> {
        let rows = self
            .accessor
            .query(&format!(
                "SELECT section, value_json, pending_json, rollout_id FROM {CONFIG_TABLE} ORDER BY section"
            ))
            .await
            .map_err(|e| classify_read_err(e.as_ref()))?;
        let mut active = Map::new();
        let mut pending = Map::new();
        let mut rollout_id = None;
        for row in rows {
            let Some(section) = row.get("section").and_then(Value::as_str) else {
                continue;
            };
            if let Some(v) = row.get("value_json").and_then(Value::as_str) {
                active.insert(section.to_string(), parse_json_col(section, v)?);
            }
            if let Some(v) = row.get("pending_json").and_then(Value::as_str) {
                pending.insert(section.to_string(), parse_json_col(section, v)?);
            }
            if rollout_id.is_none() {
                rollout_id = row
                    .get("rollout_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
        }
        Ok(StoreSnapshot {
            active: Value::Object(active),
            pending: Value::Object(pending),
            rollout_id,
        })
    }

    /// 空表首启导入：先用 `load_cfg_from_doc` 全量校验，再剔除本机段与 `--config` DSN 自身段后入库。
    /// 返回实际导入的段数（非空表返回 0，不覆盖）。
    pub async fn import_if_empty(
        &self,
        doc: &Value,
        exclude_section: Option<&str>,
        actor: &str,
    ) -> Result<usize, String> {
        if self.row_count().await? > 0 {
            return Ok(0);
        }
        let orig_yaml: serde_yaml::Value =
            serde_yaml::to_value(doc).map_err(|e| format!("doc to yaml: {e}"))?;
        load_cfg_from_doc(&orig_yaml, Path::new("."), "config-import")?;
        let mut clean = doc.clone();
        let imported = {
            let obj = clean
                .as_object_mut()
                .ok_or_else(|| "config doc must be a JSON object".to_string())?;
            for key in LOCAL_ONLY_SECTIONS {
                obj.remove(*key);
            }
            if let Some(sec) = exclude_section {
                obj.remove(sec);
            }
            obj.len()
        };
        if imported == 0 {
            return Err("no importable config sections after stripping local-only sections".into());
        }

        let tx = self
            .accessor
            .begin()
            .await
            .map_err(|e| format!("begin import: {e}"))?;
        let now = now_millis();
        for (section, val) in clean.as_object().expect("checked above") {
            let text = serde_json::to_string(val).map_err(|e| format!("encode {section}: {e}"))?;
            tx.exec(
                &format!(
                    "INSERT INTO {CONFIG_TABLE} (section, value_json, pending_json, rollout_id, updated_at, updated_by) VALUES ({}, {}, NULL, NULL, {}, {})",
                    self.ph(1), self.ph(2), self.ph(3), self.ph(4)
                ),
                &[
                    Value::String(section.clone()),
                    Value::String(text),
                    Value::String(now.clone()),
                    Value::String(actor.to_string()),
                ],
            )
            .await
            .map_err(|e| format!("insert {section}: {e}"))?;
        }
        tx.commit()
            .await
            .map_err(|e| format!("commit import: {e}"))?;
        Ok(imported)
    }

    /// 老站点升级自播种（platform 转表管理段，2026-12-16）：段缺席时写入一份基线值。
    /// 供 supervisor 启动期兜底——upgrade 前导入的表无 platform（旧版 LOCAL_ONLY 剥除），
    /// 不播种则升级后 platform 特权面静默失效。段已存在即 no-op（表值优先，绝不覆盖）。
    pub async fn seed_section_if_absent(
        &self,
        section: &str,
        value: &Value,
        actor: &str,
    ) -> Result<bool, String> {
        let tx = self
            .accessor
            .begin()
            .await
            .map_err(|e| format!("begin seed: {e}"))?;
        let rows = tx
            .query(
                &format!(
                    "SELECT section FROM {CONFIG_TABLE} WHERE section = {}",
                    self.ph(1)
                ),
                &[Value::String(section.to_string())],
            )
            .await
            .map_err(|e| format!("check {section}: {e}"))?;
        if !rows.is_empty() {
            return Ok(false);
        }
        let text = serde_json::to_string(value).map_err(|e| format!("encode {section}: {e}"))?;
        let now = now_millis();
        tx.exec(
            &format!(
                "INSERT INTO {CONFIG_TABLE} (section, value_json, pending_json, rollout_id, updated_at, updated_by) VALUES ({}, {}, NULL, NULL, {}, {})",
                self.ph(1), self.ph(2), self.ph(3), self.ph(4)
            ),
            &[
                Value::String(section.to_string()),
                Value::String(text),
                Value::String(now.clone()),
                Value::String(actor.to_string()),
            ],
        )
        .await
        .map_err(|e| format!("seed {section}: {e}"))?;
        tx.commit().await.map_err(|e| format!("commit seed: {e}"))?;
        Ok(true)
    }

    /// 全局 CAS 暂存：表内已有在途 `rollout_id` 或基线不匹配即冲突（调用方持全局锁，锁外零写）。
    pub async fn stage_sections(
        &self,
        base_rollout: Option<&str>,
        patch: &[(String, Option<Value>)],
        actor: &str,
    ) -> Result<String, String> {
        let tx = self
            .accessor
            .begin()
            .await
            .map_err(|e| format!("begin stage: {e}"))?;
        let rows = tx
            .query(
                &format!(
                    "SELECT DISTINCT rollout_id FROM {CONFIG_TABLE} WHERE rollout_id IS NOT NULL"
                ),
                &[],
            )
            .await
            .map_err(|e| format!("check rollout lock: {e}"))?;
        let current = rows
            .first()
            .and_then(|r| r.get("rollout_id"))
            .and_then(Value::as_str);
        match (current, base_rollout) {
            (Some(_), None) => return Err("config rollout already in progress (409)".into()),
            (Some(cur), Some(base)) if cur != base => {
                return Err(format!("stale rollout_id (current {cur}, got {base})"));
            }
            (None, Some(_)) => return Err("no active rollout matching base_rollout".into()),
            _ => {}
        }
        let id = new_rollout_id();
        let now = now_millis();
        for (section, val) in patch {
            let pending_text = match val {
                Some(v) => {
                    serde_json::to_string(v).map_err(|e| format!("encode {section}: {e}"))?
                }
                None => "null".to_string(),
            };
            let update_params = [
                Value::String(pending_text.clone()),
                Value::String(id.clone()),
                Value::String(now.clone()),
                Value::String(actor.to_string()),
                Value::String(section.clone()),
            ];
            let n = tx
                .exec(
                    &format!(
                        "UPDATE {CONFIG_TABLE} SET pending_json = {}, rollout_id = {}, updated_at = {}, updated_by = {} WHERE section = {}",
                        self.ph(1), self.ph(2), self.ph(3), self.ph(4), self.ph(5)
                    ),
                    &update_params,
                )
                .await
                .map_err(|e| format!("stage {section}: {e}"))?;
            if n == 0 {
                tx.exec(
                    &format!(
                        "INSERT INTO {CONFIG_TABLE} (section, value_json, pending_json, rollout_id, updated_at, updated_by) VALUES ({}, NULL, {}, {}, {}, {})",
                        self.ph(1), self.ph(2), self.ph(3), self.ph(4), self.ph(5)
                    ),
                    &[
                        Value::String(section.clone()),
                        Value::String(pending_text),
                        Value::String(id.clone()),
                        Value::String(now.clone()),
                        Value::String(actor.to_string()),
                    ],
                )
                .await
                .map_err(|e| format!("insert staged {section}: {e}"))?;
            }
        }
        tx.commit()
            .await
            .map_err(|e| format!("commit stage: {e}"))?;
        Ok(id)
    }

    /// 全部目标槽位 `Ready` 后原子落盘：JSON `null` 墓碑删除该段，其余 `pending_json` → `value_json`。
    pub async fn commit_rollout(&self, rollout_id: &str) -> Result<(), String> {
        let tx = self
            .accessor
            .begin()
            .await
            .map_err(|e| format!("begin commit: {e}"))?;
        let rows = tx
            .query(
                &format!(
                    "SELECT section, pending_json FROM {CONFIG_TABLE} WHERE rollout_id = {}",
                    self.ph(1)
                ),
                &[Value::String(rollout_id.to_string())],
            )
            .await
            .map_err(|e| format!("read rollout rows: {e}"))?;
        if rows.is_empty() {
            return Err(format!(
                "rollout {rollout_id} not found or already committed"
            ));
        }
        for row in &rows {
            let section = row
                .get("section")
                .and_then(Value::as_str)
                .ok_or_else(|| "rollout row missing section".to_string())?;
            let pending = row
                .get("pending_json")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("rollout row {section} missing pending_json"))?;
            if pending == "null" {
                tx.exec(
                    &format!("DELETE FROM {CONFIG_TABLE} WHERE section = {}", self.ph(1)),
                    &[Value::String(section.to_string())],
                )
                .await
                .map_err(|e| format!("commit delete {section}: {e}"))?;
            } else {
                tx.exec(
                    &format!(
                        "UPDATE {CONFIG_TABLE} SET value_json = {}, pending_json = NULL, rollout_id = NULL WHERE section = {}",
                        self.ph(1), self.ph(2)
                    ),
                    &[Value::String(pending.to_string()), Value::String(section.to_string())],
                )
                .await
                .map_err(|e| format!("commit {section}: {e}"))?;
            }
        }
        tx.commit()
            .await
            .map_err(|e| format!("commit rollout: {e}"))?;
        Ok(())
    }

    /// 追加一条审计流水（id 由时间戳+pid+序号生成，字典序 ≈ 时间序）。
    pub async fn insert_audit(&self, row: AuditRow) -> Result<(), String> {
        let patch_text = match &row.patch {
            Some(p) => Value::String(
                serde_json::to_string(p).map_err(|e| format!("encode audit patch: {e}"))?,
            ),
            None => Value::Null,
        };
        let tx = self
            .accessor
            .begin()
            .await
            .map_err(|e| format!("begin audit: {e}"))?;
        tx.exec(
            &format!(
                "INSERT INTO {AUDIT_TABLE} (id, ts, actor, action, sections, generation, sha256_before, sha256_after, patch_json) VALUES ({}, {}, {}, {}, {}, {}, {}, {}, {})",
                self.ph(1), self.ph(2), self.ph(3), self.ph(4), self.ph(5),
                self.ph(6), self.ph(7), self.ph(8), self.ph(9)
            ),
            &[
                Value::String(new_audit_id()),
                Value::String(now_millis()),
                Value::String(row.actor),
                Value::String(row.action),
                Value::String(row.sections.join(",")),
                Value::String(row.generation.to_string()),
                row.sha256_before.map(Value::String).unwrap_or(Value::Null),
                row.sha256_after.map(Value::String).unwrap_or(Value::Null),
                patch_text,
            ],
        )
        .await
        .map_err(|e| format!("insert audit: {e}"))?;
        tx.commit()
            .await
            .map_err(|e| format!("commit audit: {e}"))?;
        Ok(())
    }

    /// 审计流水查询（新→旧；limit 夹取 1..=1000，字面量拼接无注入面）。
    pub async fn query_audit(&self, limit: u32) -> Result<Vec<Value>, String> {
        let rows = self
            .accessor
            .query(&format!(
                "SELECT id, ts, actor, action, sections, generation, sha256_before, sha256_after, patch_json FROM {AUDIT_TABLE} ORDER BY id DESC LIMIT {}",
                limit.clamp(1, 1000)
            ))
            .await
            .map_err(|e| classify_read_err(e.as_ref()))?;
        let mut out = Vec::with_capacity(rows.len());
        for mut row in rows {
            let obj = match row.as_object_mut() {
                Some(o) => o,
                None => continue,
            };
            if let Some(text) = obj.get("patch_json").and_then(Value::as_str) {
                let parsed = parse_json_col("audit", text)?;
                obj.insert("patch".into(), parsed);
            }
            obj.remove("patch_json");
            out.push(Value::Object(std::mem::take(obj)));
        }
        Ok(out)
    }

    pub async fn revert_pending(&self) -> Result<(), String> {
        self.accessor
            .exec(&format!(
                "UPDATE {CONFIG_TABLE} SET pending_json = NULL, rollout_id = NULL WHERE pending_json IS NOT NULL"
            ))
            .await
            .map_err(|e| format!("revert pending: {e}"))?;
        Ok(())
    }

    async fn row_count(&self) -> Result<i64, String> {
        let rows = self
            .accessor
            .query(&format!("SELECT COUNT(*) AS n FROM {CONFIG_TABLE}"))
            .await
            .map_err(|e| format!("count {CONFIG_TABLE}: {e}"))?;
        Ok(rows
            .first()
            .and_then(|r| r.get("n"))
            .and_then(Value::as_i64)
            .unwrap_or(0))
    }

    fn ph(&self, idx: usize) -> String {
        if self.accessor.dialect_info().caps.placeholder == PlaceholderStyle::Dollar {
            format!("${idx}")
        } else {
            "?".to_string()
        }
    }
}

fn parse_json_col(section: &str, raw: &str) -> Result<Value, String> {
    serde_json::from_str(raw).map_err(|e| format!("corrupt {section} json: {e}"))
}

fn now_millis() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().to_string())
        .unwrap_or_else(|_| "0".into())
}

fn new_rollout_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("ro-{}-{}-{seq}", now_millis(), std::process::id())
}

fn new_audit_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    // pid/seq 定宽零填充：字典序（ORDER BY id DESC）= 时间序，seq 跨位数（9→10）也不会
    // 让旧行排到新行之前。
    format!("ca-{}-{:010}-{:010}", now_millis(), std::process::id(), seq)
}

#[cfg(test)]
mod tests {
    use only_js::bridge::db_backend::DbBackendRegistry;
    use only_js::bridge::db_error::{BridgeError, DbErrorCategory, SessionDisposition};

    use super::*;

    #[test]
    fn given_boxed_bridge_error_with_pg_code_when_classified_then_missing_table_prefix() {
        // Given: accessor 的 Box<dyn Error> 内含带 PG 42P01 的 BridgeError
        let e: Box<dyn std::error::Error + Send + Sync> = Box::new(fake_err(
            "relation does not exist",
            Some(serde_json::json!("42P01")),
        ));
        // When / Then: 归类为 missing-table（首启 ensure_schema 触发）
        assert!(classify_read_err(e.as_ref()).starts_with("missing-table:"));
        let plain: Box<dyn std::error::Error + Send + Sync> =
            Box::new(fake_err("connection refused", None));
        assert!(!classify_read_err(plain.as_ref()).starts_with("missing-table:"));
        let sqlite_like: Box<dyn std::error::Error + Send + Sync> =
            Box::new(fake_err("no such table: _oj_config", None));
        assert!(classify_read_err(sqlite_like.as_ref()).starts_with("missing-table:"));
    }

    fn fake_err(msg: &str, vendor: Option<serde_json::Value>) -> BridgeError {
        let mut data = serde_json::Map::new();
        if let Some(v) = vendor {
            data.insert("vendor_code".into(), v);
        }
        BridgeError {
            category: DbErrorCategory::Syntax,
            retryable: false,
            session_disposition: SessionDisposition::Keep,
            message: msg.into(),
            data,
        }
    }

    #[test]
    fn given_sqlite_missing_table_error_when_is_missing_table_then_true_for_no_such_table_only() {
        // Given: SQLite 消息、MySQL 1146、PG 42P01、ODBC 42S02、达梦 -2106 与普通语法错误
        let sqlite = fake_err("no such table: _oj_config", None);
        let mysql = fake_err("Table 'app._oj_config' doesn't exist", Some(1146.into()));
        let pg = fake_err("relation does not exist", Some("42P01".into()));
        let odbc = fake_err("table not found", Some("42S02".into()));
        let dm = fake_err("table not exists", Some((-2106).into()));
        let syntax = fake_err("near \"SELEC\": syntax error", None);

        // When / Then: 仅缺表错误命中
        assert!(is_missing_table(&sqlite));
        assert!(is_missing_table(&mysql));
        assert!(is_missing_table(&pg));
        assert!(is_missing_table(&odbc));
        assert!(is_missing_table(&dm));
        assert!(!is_missing_table(&syntax));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn given_empty_table_when_import_if_empty_then_local_sections_excluded_and_invalid_doc_rejected()
     {
        // Given: 空 SQLite `_oj_config` 与含本机禁改段的合法/非法文档
        let store = store().await;
        let doc = serde_json::json!({
            "vars": {"PORT": 3000},
            "db": {"default": "sqlite://cfg.db"},
            "secrets": {"private_key_path": "/etc/key.pem"},
            "mounts": [{"prefix": "/x", "api": "src/x"}]
        });
        let bad = serde_json::json!({"mounts": [{"prefix": "", "api": "src"}]});

        // When: 导入非法文档后导入合法文档，并重复导入另一文档
        let err = store.import_if_empty(&bad, None, "init").await.unwrap_err();
        let first = store
            .import_if_empty(&doc, Some("db"), "init")
            .await
            .unwrap();
        let second = store
            .import_if_empty(&serde_json::json!({"vars": {"A": "1"}}), None, "init")
            .await
            .unwrap();

        // Then: 非法拒绝且不落表；合法仅导入 vars；非空不覆盖
        assert!(!err.is_empty());
        assert_eq!(first, 1);
        assert_eq!(second, 0);
        assert_eq!(
            store.load_active_doc().await.unwrap().unwrap(),
            serde_json::json!({"vars": {"PORT": 3000}})
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn given_staged_section_when_revert_then_value_json_unchanged() {
        // Given: 已提交 vars={A:1}，随后暂存 vars={A:2}
        let store = store().await;
        store
            .import_if_empty(&serde_json::json!({"vars": {"A": "1"}}), None, "init")
            .await
            .unwrap();
        let ro = store
            .stage_sections(
                None,
                &[("vars".into(), Some(serde_json::json!({"A": "2"})))],
                "admin",
            )
            .await
            .unwrap();

        // When: 回滚暂存
        store.revert_pending().await.unwrap();

        // Then: 生效文档仍为 {A:1}，且无在途 rollout_id
        let snap = store.snapshot().await.unwrap();
        assert_eq!(snap.active, serde_json::json!({"vars": {"A": "1"}}));
        assert_eq!(snap.rollout_id, None);
        assert!(store.commit_rollout(&ro).await.is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn given_deleted_section_when_staged_then_json_null_tombstone_commits_removal() {
        // Given: 已提交 vars 与 audit 两段，暂存删除 vars
        let store = store().await;
        store
            .import_if_empty(
                &serde_json::json!({"vars": {"A": "1"}, "audit": {"max_entries": 10}}),
                None,
                "init",
            )
            .await
            .unwrap();
        let ro = store
            .stage_sections(None, &[("vars".into(), None)], "admin")
            .await
            .unwrap();

        // When: 提交该 rollout
        store.commit_rollout(&ro).await.unwrap();

        // Then: vars 被移除，audit 保留
        let snap = store.snapshot().await.unwrap();
        assert_eq!(
            snap.active,
            serde_json::json!({"audit": {"max_entries": 10}})
        );
        assert_eq!(snap.pending, serde_json::json!({}));
        assert_eq!(snap.rollout_id, None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn given_stale_rollout_id_when_stage_or_commit_then_cas_conflict() {
        // Given: 在途 rollout r1
        let store = store().await;
        store.ensure_schema().await.unwrap();
        let r1 = store
            .stage_sections(
                None,
                &[("vars".into(), Some(serde_json::json!({"A": "1"})))],
                "admin",
            )
            .await
            .unwrap();

        // When: 无基线或持错误基线再次暂存，或用错误 id 提交
        let busy = store
            .stage_sections(
                None,
                &[("vars".into(), Some(serde_json::json!({"A": "2"})))],
                "admin",
            )
            .await;
        let stale = store
            .stage_sections(
                Some("ro-stale"),
                &[("vars".into(), Some(serde_json::json!({"A": "3"})))],
                "admin",
            )
            .await;
        let wrong_commit = store.commit_rollout("ro-stale").await;

        // Then: 全部冲突，原暂存不被污染
        assert!(busy.is_err() && stale.is_err() && wrong_commit.is_err());
        let snap = store.snapshot().await.unwrap();
        assert_eq!(snap.rollout_id.as_deref(), Some(r1.as_str()));
        assert_eq!(snap.pending, serde_json::json!({"vars": {"A": "1"}}));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn given_audit_rows_when_query_then_newest_first_with_parsed_patch() {
        // Given: 两条审计流水（put → revert），patch 已脱敏后入库
        let store = store().await;
        store
            .insert_audit(AuditRow {
                actor: "http_put:2".into(),
                action: "put".into(),
                sections: vec!["auth".into()],
                generation: 5,
                sha256_before: Some("aaa".into()),
                sha256_after: Some("bbb".into()),
                patch: Some(serde_json::json!({"auth": {"jwt_secret": "******"}})),
            })
            .await
            .unwrap();
        store
            .insert_audit(AuditRow {
                actor: "revert:2".into(),
                action: "revert".into(),
                sections: vec!["auth".into()],
                generation: 5,
                sha256_before: Some("bbb".into()),
                sha256_after: None,
                patch: None,
            })
            .await
            .unwrap();

        // When: 查询流水
        let rows = store.query_audit(10).await.unwrap();

        // Then: 新→旧；patch_json 解析为 patch 对象；无 patch 的行动作为 null
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[0]["action"], "revert");
        assert_eq!(rows[0]["actor"], "revert:2");
        assert_eq!(rows[0]["generation"], "5");
        assert_eq!(rows[0]["patch"], Value::Null);
        assert_eq!(rows[1]["action"], "put");
        assert_eq!(rows[1]["sections"], "auth");
        assert_eq!(rows[1]["sha256_before"], "aaa");
        assert_eq!(rows[1]["patch"]["auth"]["jwt_secret"], "******");
    }

    async fn store() -> ConfigStore {
        let reg = DbBackendRegistry::builtin();
        let s = ConfigStore::connect(&reg, "sqlite://:memory:", std::path::Path::new("."))
            .await
            .unwrap();
        s.ensure_schema().await.unwrap();
        s
    }
}
