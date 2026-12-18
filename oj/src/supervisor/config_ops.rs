//! `_system/config` CRUD 的 supervisor 侧处理（v0.2.3 自 mod.rs 拆出）：
//! ConfigOp 分发（Get 脱敏摘要 / Apply 暂存与换代 / Revert / Rollback / Audit 查询）
//! 与审计落痕。Supervisor 私有字段与换代主路径（apply_patch）同仓可见——子模块
//! 直访 `super` 的字段与方法，主循环经 `handle_config_op` 调入。

use serde_json::Value;
use tokio::sync::mpsc;

use super::{SupEvent, Supervisor, WorkerSlot, cfg_from_doc};
use crate::config_policy::redacted_sha256;

#[cfg(any(unix, windows))]
impl Supervisor {
    /// 审计落痕（v0.2.3，best-effort）：写动词成功后落一行；落痕失败不回滚已生效
    /// 的配置（回滚会让响应与实际状态分叉），只打 error 日志。
    async fn record_audit(&self, row: crate::config_store::AuditRow) {
        let Some(store) = self.store.as_ref() else {
            return;
        };
        if let Err(e) = store.insert_audit(row).await {
            tracing::error!("config audit insert failed: {e}");
        }
    }

    /// `_system/config` CRUD 的 supervisor 侧处理（Task 9）。返回 (data, held_caller)：
    /// Apply(wait=true) 走与 reload 触发同一套换代 + held-caller 语义。
    pub(super) async fn handle_config_op(
        &mut self,
        op: serve::reload::ConfigOp,
        caller: Option<(usize, u32)>,
        events_tx: &mpsc::UnboundedSender<SupEvent>,
        events: &mut mpsc::UnboundedReceiver<SupEvent>,
    ) -> (u16, Value, Option<WorkerSlot>) {
        match op {
            serve::reload::ConfigOp::Get => {
                let red = crate::config_policy::redact_config(&self.doc).doc;
                let pending = if let Some(store) = &self.store {
                    match store.snapshot().await {
                        Ok(v) => v.pending,
                        Err(e) => return (500, Value::String(e), None),
                    }
                } else {
                    Value::Null
                };
                // pending 与 active 同一脱敏口径（评审 Critical：未脱敏 pending 会把
                // 暂存中的明文密钥泄漏给任意认证用户）；墓碑（null）原样保留。
                let staged = pending.as_object().is_some_and(|o| !o.is_empty());
                let redacted_pending = if pending.is_object() {
                    crate::config_policy::redact_config(&pending).doc
                } else {
                    pending
                };
                // sha 对脱敏后 doc 计算（评审：未脱敏 sha = 离线猜密钥 oracle）。
                let sha = redacted_sha256(&self.doc);
                let workers: Vec<Value> = self
                    .slots
                    .iter()
                    .enumerate()
                    .filter_map(|(i, s)| {
                        s.as_ref().map(|s| {
                            serde_json::json!({
                                "worker_index": i,
                                "pid": s.pid,
                                "generation": s.generation
                            })
                        })
                    })
                    .collect();
                (
                    200,
                    serde_json::json!({
                        "doc": red,
                        "pending": redacted_pending,
                        "sha256": sha,
                        "apply_status": if staged { "staged" } else { "idle" },
                        "generation": self.reload_generation,
                        "workers": workers,
                        "leader_status": "ok",
                        "dsn_mode": self.dsn_mode,
                    }),
                    None,
                )
            }
            serve::reload::ConfigOp::Apply {
                patch,
                actor,
                force,
                wait,
            } => {
                // 掩码占位还原（Task 4 契约）：客户端回写含 `******` 的段（GET 脱敏
                // 回文）时，仅 masked_paths 上的占位还原为库存原值，其余拒绝。
                let masked = crate::config_policy::redact_config(&self.doc).masked_paths;
                let mut restored = Vec::with_capacity(patch.len());
                for (sec, val) in patch {
                    match val {
                        Some(v) if v.to_string().contains("******") => {
                            let sec_paths: std::collections::BTreeSet<String> = masked
                                .iter()
                                .filter(|p| p.split('.').next() == Some(sec.as_str()))
                                .cloned()
                                .collect();
                            // 段名包一层：restore 的 masked 路径带完整 `sec.key` 前缀。
                            let stored_sec = self.doc.get(&sec).cloned().unwrap_or(Value::Null);
                            let wrapped_in = serde_json::json!({ sec.clone(): v });
                            let wrapped_stored = serde_json::json!({ sec.clone(): stored_sec });
                            let r = match crate::config_policy::restore_masked_secrets(
                                &wrapped_in,
                                &wrapped_stored,
                                &sec_paths,
                            ) {
                                Ok(v) => v,
                                Err(e) => return (400, Value::String(e), None),
                            };
                            let restored_sec = r.get(&sec).cloned().unwrap_or(Value::Null);
                            restored.push((sec, Some(restored_sec)));
                        }
                        other => restored.push((sec, other)),
                    }
                }
                if !wait {
                    // `?wait=0`：仅 CAS 暂存（HTTP 层返 202），换代由后续 reload 触发
                    // （patch 为空的 POST 会合并 staged 段）或下一次 PUT 同步生效。
                    // 段白名单在暂存口同样生效（评审 #4：禁改段 202 入账后每次
                    // stage 409、reload 400 且不清账 → CAS 卡死到显式 revert）。
                    let dsn_section = self.args.config.as_deref();
                    for (sec, _) in &restored {
                        if let Err(e) =
                            crate::config_policy::validate_writable_section(sec, dsn_section)
                        {
                            return (400, Value::String(e), None);
                        }
                    }
                    let Some(store) = self.store.as_ref() else {
                        return (409, Value::String("staging requires DSN mode".into()), None);
                    };
                    let ro = match store.stage_sections(None, &restored, &actor).await {
                        Ok(v) => v,
                        Err(e) => return (409, Value::String(e), None),
                    };
                    let sections: Vec<String> = restored.iter().map(|(s, _)| s.clone()).collect();
                    let patch = redact_patch(&restored);
                    self.record_audit(crate::config_store::AuditRow {
                        actor: actor.clone(),
                        action: "stage".into(),
                        sections,
                        generation: self.reload_generation,
                        sha256_before: Some(redacted_sha256(&self.doc)),
                        sha256_after: None,
                        patch: Some(patch),
                    })
                    .await;
                    return (
                        202,
                        serde_json::json!({"staged": true, "rollout_id": ro}),
                        None,
                    );
                }
                let before_sha = redacted_sha256(&self.doc);
                let sections: Vec<String> = restored.iter().map(|(s, _)| s.clone()).collect();
                let patch_red = redact_patch(&restored);
                let (status, body, held) = self
                    .apply_patch(restored, &actor, caller, force, events_tx, events)
                    .await;
                if status == 200 {
                    // 动作名：http_put/http_delete 取前缀；reload_api（POST 触发，
                    // 含合并 staged 生效）记 reload、sections 用 applied 清单。
                    let (action, sections) = match actor.split(':').next() {
                        Some("http_put") => ("put", sections),
                        Some("http_delete") => ("delete", sections),
                        _ => {
                            let applied: Vec<String> = body
                                .get("applied")
                                .and_then(Value::as_array)
                                .map(|a| {
                                    a.iter()
                                        .filter_map(Value::as_str)
                                        .map(str::to_string)
                                        .collect()
                                })
                                .unwrap_or_default();
                            ("reload", applied)
                        }
                    };
                    let is_reload = action == "reload";
                    self.record_audit(crate::config_store::AuditRow {
                        actor: actor.clone(),
                        action: action.into(),
                        sections,
                        generation: body
                            .get("generation")
                            .and_then(Value::as_u64)
                            .unwrap_or(self.reload_generation),
                        sha256_before: Some(before_sha),
                        sha256_after: Some(redacted_sha256(&self.doc)),
                        patch: (!is_reload).then_some(patch_red),
                    })
                    .await;
                }
                (status, body, held)
            }
            serve::reload::ConfigOp::Revert { actor } => {
                let pending_sections: Vec<String> = if let Some(store) = &self.store {
                    match store.snapshot().await {
                        Ok(snap) => {
                            if let Err(e) = store.revert_pending().await {
                                return (500, Value::String(e), None);
                            }
                            snap.pending
                                .as_object()
                                .map(|o| o.keys().cloned().collect())
                                .unwrap_or_default()
                        }
                        Err(e) => return (500, Value::String(e), None),
                    }
                } else {
                    Vec::new()
                };
                self.record_audit(crate::config_store::AuditRow {
                    actor,
                    action: "revert".into(),
                    sections: pending_sections,
                    generation: self.reload_generation,
                    sha256_before: Some(redacted_sha256(&self.doc)),
                    sha256_after: None,
                    patch: None,
                })
                .await;
                (200, serde_json::json!({"reverted": true}), None)
            }
            serve::reload::ConfigOp::Rollback { actor } => {
                let Some(prev) = self.previous_doc.clone() else {
                    return (
                        409,
                        Value::String("no previous doc to roll back to".into()),
                        None,
                    );
                };
                // 回滚前先清掉在途 staged 账：rollback 是「放弃全部未提交改动、回到上一
                // 代」，in-flight 暂存（如 ?wait=0 后）若不清，stage_sections 会恒 409
                // 且 pending 残留让 GET 与表状态分叉。
                let from_doc = self.doc.clone();
                let rollback_from_sha = redacted_sha256(&from_doc);
                let prev_cfg =
                    match cfg_from_doc(&prev, &self.config_dir, &self.args, self.dsn_mode) {
                        Ok(v) => v,
                        Err((c, m)) => return (c, Value::String(m), None),
                    };
                let mut patch: Vec<(String, Option<Value>)> = Vec::new();
                if let (Some(cur), Some(prev_obj)) = (from_doc.as_object(), prev.as_object()) {
                    for (sec, v) in prev_obj {
                        patch.push((sec.clone(), Some(v.clone())));
                    }
                    for (sec, _) in cur {
                        if !prev_obj.contains_key(sec) {
                            patch.push((sec.clone(), None));
                        }
                    }
                }
                // 回写 DSN 表（评审 #5：仅内存回滚会使 value_json 仍是旧值，
                // supervisor 重启"复活"已回滚的配置，GET 与表分叉）。写表失败必须显式
                // 报错（不能 200 撒谎让内存/表分叉），并因此不落审计行、不换代。
                if let Some(store) = &self.store {
                    if let Err(e) = store.revert_pending().await {
                        return (500, Value::String(e), None);
                    }
                    if !patch.is_empty() {
                        let ro = match store.stage_sections(None, &patch, "rollback").await {
                            Ok(ro) => ro,
                            Err(e) => return (500, Value::String(e), None),
                        };
                        if let Err(e) = store.commit_rollout(&ro).await {
                            return (500, Value::String(e), None);
                        }
                    }
                }
                let target = self.target_workers;
                let held = match self
                    .roll_slots(&prev, &prev_cfg, target, caller, events_tx, events)
                    .await
                {
                    Ok(v) => v,
                    Err(e) => {
                        // 表已写到 prev，而 roll_slots 内部已把槽回滚到 from_doc：
                        // 补写表回 from_doc（best-effort），避免表/内存分叉。
                        if let Some(store) = &self.store
                            && let Some(cur_obj) = from_doc.as_object()
                        {
                            let back: Vec<(String, Option<Value>)> = cur_obj
                                .iter()
                                .map(|(k, v)| (k.clone(), Some(v.clone())))
                                .collect();
                            let _ = store.revert_pending().await;
                            match store.stage_sections(None, &back, "rollback").await {
                                Ok(ro) => {
                                    if let Err(e2) = store.commit_rollout(&ro).await {
                                        tracing::error!(
                                            "rollback failure-path table restore commit failed: {e2}"
                                        );
                                    }
                                }
                                Err(e2) => tracing::error!(
                                    "rollback failure-path table restore stage failed: {e2}"
                                ),
                            }
                        }
                        return (500, Value::String(e), None);
                    }
                };
                self.doc = prev.clone();
                // 锁基线同步刷新（spec 裁决 #6）：保持审计/断言流水干净；resolve 失败
                // best-effort（保留旧基线，下次 reload 的锁 diff 兜底自愈）。先于
                // prev_cfg move 计算。
                match crate::serve_cmd::release_locks(&prev_cfg, &self.config_dir) {
                    Ok(l) => self.locks = l,
                    Err(e) => {
                        tracing::warn!("rollback lock baseline refresh failed: {e}");
                    }
                }
                self.cfg = prev_cfg;
                self.reload_generation += 1;
                // previous_doc 轮转：回滚源成为新的「上一代」，支持连续 rollback 往返。
                self.previous_doc = Some(from_doc);
                if self.store.is_some() {
                    let sections: Vec<String> = patch.iter().map(|(s, _)| s.clone()).collect();
                    self.record_audit(crate::config_store::AuditRow {
                        actor,
                        action: "rollback".into(),
                        sections,
                        generation: self.reload_generation,
                        sha256_before: Some(rollback_from_sha),
                        sha256_after: Some(redacted_sha256(&self.doc)),
                        patch: Some(redact_patch(&patch)),
                    })
                    .await;
                }
                (
                    200,
                    serde_json::json!({
                        "rolled_back": true,
                        "generation": self.reload_generation
                    }),
                    held,
                )
            }
            serve::reload::ConfigOp::Audit { limit } => {
                let Some(store) = &self.store else {
                    return (409, Value::String("audit requires DSN mode".into()), None);
                };
                match store.query_audit(limit).await {
                    Ok(rows) => (200, Value::Array(rows), None),
                    Err(e) => (500, Value::String(e), None),
                }
            }
        }
    }
}

/// 补丁段 → {section: value|null} 对象后按统一口径脱敏（审计落库不含明文密钥；
/// 墓碑 null 原样保留）。
#[cfg(any(unix, windows))]
fn redact_patch(patch: &[(String, Option<Value>)]) -> Value {
    let mut obj = serde_json::Map::new();
    for (sec, v) in patch {
        obj.insert(sec.clone(), v.clone().unwrap_or(Value::Null));
    }
    crate::config_policy::redact_config(&Value::Object(obj)).doc
}
