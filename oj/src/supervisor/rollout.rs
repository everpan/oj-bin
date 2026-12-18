//! 配置换代执行（v0.2.3 自 mod.rs 拆出）：N+1 滚动换代（roll_slots）与
//! 补丁应用主路径（apply_patch——stage/commit/diff/换代/写回 DSN 表）。
//! 调用方：mod.rs 主循环（WorkerToSup::Apply）、config_ops（Apply/Rollback）。

use std::time::Duration;

use only_js::config::{Config, LoadedConfig, load_cfg_from_doc, load_with_extra};
use serde_json::Value;
use tokio::sync::mpsc;

use super::{
    SupEvent, SupToWorker, Supervisor, WorkerSlot, build_candidate_doc, cfg_from_doc, write_frame,
};
use crate::serve_cmd;

#[cfg(any(unix, windows))]
impl Supervisor {
    /// N+1 滚动换代：先替换 0 号槽（停任务闸 → 新槽 Ready 放闸 → 排空旧槽），再逐槽替换 HTTP 槽位，
    /// 最后扩缩容。任意时刻至多 1 个旧槽排空，存活 worker ≤ N+1。
    pub(super) async fn roll_slots(
        &mut self,
        candidate: &Value,
        next_cfg: &Config,
        new_target: usize,
        caller: Option<(usize, u32)>,
        events_tx: &mpsc::UnboundedSender<SupEvent>,
        events: &mut mpsc::UnboundedReceiver<SupEvent>,
    ) -> Result<Option<WorkerSlot>, String> {
        self.pending_doc = Some(candidate.clone());
        let result = self
            .roll_slots_inner(next_cfg, new_target, caller, events_tx, events)
            .await;
        self.pending_doc = None;
        result
    }

    async fn roll_slots_inner(
        &mut self,
        next_cfg: &Config,
        new_target: usize,
        caller: Option<(usize, u32)>,
        events_tx: &mpsc::UnboundedSender<SupEvent>,
        events: &mut mpsc::UnboundedReceiver<SupEvent>,
    ) -> Result<Option<WorkerSlot>, String> {
        let old_target = self.target_workers;
        let mut held_caller: Option<WorkerSlot> = None;
        let drain_timeout = Duration::from_secs(next_cfg.server.drain_timeout);
        let ready_timeout = Duration::from_secs(next_cfg.server.rollout_timeout);

        // 1. 0 号 Leader 槽：先关任务闸，再拉新槽，新槽放闸后排空旧槽（若为调用方槽则延后）
        if let Some(old0) = self.slots.first_mut().and_then(|s| s.take()) {
            let mut slot0 = Some(old0);
            self.stop_tasks(0, events).await;
            let mut spawned = false;
            for attempt in 1..=3 {
                match self.spawn_slot(0, events_tx).await {
                    Ok(()) => match self.wait_ready(0, events, ready_timeout).await {
                        Ok(()) => {
                            spawned = true;
                            break;
                        }
                        Err(e) => tracing::warn!(attempt, "slot 0 ready failed: {e}"),
                    },
                    Err(e) => tracing::warn!(attempt, "slot 0 spawn failed: {e}"),
                }
            }
            if !spawned {
                if let Some(new) = self.slots[0].take() {
                    self.wait_drain(new, Duration::from_secs(5), events).await;
                }
                self.slots[0] = slot0.take();
                self.open_tasks(0).await;
                return Err("slot 0 failed to restart after 3 attempts".into());
            }
            self.open_tasks(0).await;
            if let Some(old) = slot0.take() {
                if caller == Some((0, old.pid)) {
                    held_caller = Some(old);
                } else {
                    self.wait_drain(old, drain_timeout, events).await;
                }
            }
        } else {
            self.spawn_slot(0, events_tx).await?;
            self.wait_ready(0, events, ready_timeout).await?;
            self.open_tasks(0).await;
        }

        // 2. 扩容：先补齐新增槽位
        for slot in old_target..new_target {
            self.spawn_slot(slot, events_tx).await?;
            self.wait_ready(slot, events, ready_timeout).await?;
        }

        // 3. 逐槽替换剩余 HTTP 槽（调用方槽排最后，先拉新槽 Ready，再排空旧槽，存活 ≤ N+1）
        let common = old_target.min(new_target);
        let mut order: Vec<usize> = (1..common).collect();
        if let Some((cs, _)) = caller
            && cs > 0
            && cs < common
        {
            order.retain(|s| *s != cs);
            order.push(cs);
        }
        for slot in order {
            let old = self.slots[slot].take();
            let mut replaced = false;
            for attempt in 1..=3 {
                match self.spawn_slot(slot, events_tx).await {
                    Ok(()) => match self.wait_ready(slot, events, ready_timeout).await {
                        Ok(()) => {
                            replaced = true;
                            break;
                        }
                        Err(e) => {
                            tracing::warn!(slot, attempt, "slot ready failed: {e}");
                            if let Some(failed) = self.slots.get_mut(slot).and_then(|x| x.take()) {
                                self.wait_drain(failed, Duration::from_secs(5), events)
                                    .await;
                            }
                        }
                    },
                    Err(e) => tracing::warn!(slot, attempt, "slot spawn failed: {e}"),
                }
            }
            if !replaced {
                if let Some(new) = self.slots[slot].take() {
                    self.wait_drain(new, Duration::from_secs(5), events).await;
                }
                self.slots[slot] = old;
                return Err(format!("slot {slot} failed to restart after 3 attempts"));
            }
            if let Some(prev) = old {
                if caller == Some((slot, prev.pid)) {
                    held_caller = Some(prev);
                } else {
                    self.wait_drain(prev, drain_timeout, events).await;
                }
            }
        }

        // 4. 缩容：排空多余槽位
        for slot in (new_target..old_target).rev() {
            if let Some(prev) = self.slots[slot].take() {
                if caller == Some((slot, prev.pid)) {
                    held_caller = Some(prev);
                } else {
                    self.wait_drain(prev, drain_timeout, events).await;
                }
            }
        }
        self.slots.truncate(new_target);
        Ok(held_caller)
    }

    /// 全局写锁 + 段白名单 + CAS 暂存 → 滚动换代 → 提交；失败回滚已替换槽位。
    pub(super) async fn apply_patch(
        &mut self,
        patch: Vec<(String, Option<Value>)>,
        actor: &str,
        caller: Option<(usize, u32)>,
        force: bool,
        events_tx: &mpsc::UnboundedSender<SupEvent>,
        events: &mut mpsc::UnboundedReceiver<SupEvent>,
    ) -> (u16, Value, Option<WorkerSlot>) {
        let lock = self.global_lock.clone();
        let _guard = match lock.try_lock() {
            Ok(g) => g,
            Err(_) => {
                return (
                    409,
                    Value::String("config rollout in progress".into()),
                    None,
                );
            }
        };
        let diff: (Vec<String>, Vec<String>, Vec<String>);
        let mut staged_rollout_slot: Option<String> = None;
        let (candidate, next_cfg, reported_pending, new_locks, lock_changed) = if self.dsn_mode {
            // reload_api 触发（patch 为空）：合并 DSN 表里未提交的 staged 段（CLI
            // init/PUT ?wait=0 暂存的），沿用其 rollout_id——换代成功后 commit 清账。
            let mut eff_patch = patch.clone();
            let mut staged_rollout: Option<String> = None;
            if patch.is_empty()
                && let Some(store) = &self.store
            {
                let snap = match store.snapshot().await {
                    Ok(v) => v,
                    Err(e) => return (500, Value::String(e), None),
                };
                staged_rollout = snap.rollout_id.clone();
                if let Some(obj) = snap.pending.as_object() {
                    for (k, v) in obj {
                        eff_patch
                            .push((k.clone(), if v.is_null() { None } else { Some(v.clone()) }));
                    }
                }
            }
            // 空 patch 且无在途暂存（纯 force 触发）：无需开 CAS 账——否则
            // stage_sections 生成空 rollout，commit_rollout 查无行报错 500。
            if eff_patch.is_empty() {
                staged_rollout = None;
            }
            staged_rollout_slot = staged_rollout;
            let dsn_section = self.args.config.as_deref();
            let (cand, cfg) =
                match build_candidate_doc(&self.doc, &eff_patch, &self.config_dir, dsn_section) {
                    Ok(v) => v,
                    Err(e) => return (400, Value::String(e), None),
                };
            // DSN 模式同样按 diff_configs 分类（三清单/unchanged 判定）——否则
            // diff 恒空、一切非 force 写入被 unchanged 短路（Task 9 冒烟抓到）。
            // CLI 挂载先 fold（spec 裁决 #1：boot/worker/YAML 分支同口径）——不 fold
            // 会使锁路径键与基线不一致 → locks_changed 恒真、applied 假报 ±name@ver。
            let mut cfg = cfg;
            if let Err(e) = serve_cmd::fold_cli_mounts(&mut cfg, &self.args) {
                return (400, Value::String(e), None);
            }
            let new_locks = match serve_cmd::release_locks(&cfg, &self.config_dir) {
                Ok(v) => v,
                Err(e) => return (400, Value::String(format!("manifests: {e}")), None),
            };
            let (old_y, new_y) = match (
                serde_json::from_value::<serde_yaml::Value>(self.doc.clone()),
                serde_json::from_value::<serde_yaml::Value>(cand.clone()),
            ) {
                (Ok(o), Ok(n)) => (o, n),
                (Err(e), _) | (_, Err(e)) => {
                    return (500, Value::String(e.to_string()), None);
                }
            };
            let mut dd = serve_cmd::diff_configs(&old_y, &new_y);
            let lock_changed = serve_cmd::apply_lock_diff(&mut dd, &self.locks, &new_locks);
            diff = dd;
            (cand, cfg, Vec::new(), new_locks, lock_changed)
        } else {
            let yaml_path = self
                .yaml_path
                .clone()
                .unwrap_or_else(|| self.config_dir.join("config.yaml"));
            let LoadedConfig { top, .. } = match load_with_extra(&yaml_path, &self.config_dir) {
                Ok(v) => v,
                Err(e) => return (400, Value::String(format!("reload yaml: {e}")), None),
            };
            let y: serde_yaml::Value = match serde_json::from_value(top.clone()) {
                Ok(v) => v,
                Err(e) => return (500, Value::String(e.to_string()), None),
            };
            let old_y: serde_yaml::Value = match serde_json::from_value(self.doc.clone()) {
                Ok(v) => v,
                Err(e) => return (500, Value::String(e.to_string()), None),
            };
            let mut d = serve_cmd::diff_configs(&old_y, &y);
            // 特权段（platform/fs，自提权封堵红线 v0.1.122 D4 / ojm PR-3）不进本代
            // effective doc：换代候选把这类段回退为当前生效值，纯特权变更则无候选
            // 差异、只推进代际。其余 restart_pending 段（vars/db/...）随换代生效——
            // 「需重启」由滚动换代本身兑现（新 worker 重建 StableState）。
            const PRIVILEGE_SEGS: [&str; 2] = ["platform", "fs"];
            let mut effective = y.clone();
            for seg in d.1.iter().filter(|s| PRIVILEGE_SEGS.contains(&s.as_str())) {
                match old_y.get(seg) {
                    Some(v) => effective[seg.as_str()] = v.clone(),
                    None => {
                        if let Some(obj) = effective.as_mapping_mut() {
                            obj.remove(serde_yaml::Value::from(seg.as_str()));
                        }
                    }
                }
            }
            // 已上报过的 pending 段（盘上值未再变）不再重复报、不算变更——重复触发
            // 归 unchanged，对齐 v1「restart_pending 只报一次，重启才生效」契约。
            d.1.retain(|seg| self.pending_reported.get(seg) != y.get(seg));
            let ecfg = match load_cfg_from_doc(&effective, &self.config_dir, "reload-effective") {
                Ok(v) => v.config,
                Err(e) => return (400, Value::String(e), None),
            };
            let mut c = ecfg;
            if let Err(e) = serve_cmd::fold_cli_mounts(&mut c, &self.args) {
                return (400, Value::String(e), None);
            }
            let new_locks = match serve_cmd::release_locks(&c, &self.config_dir) {
                Ok(v) => v,
                Err(e) => return (400, Value::String(format!("manifests: {e}")), None),
            };
            let lock_changed = serve_cmd::apply_lock_diff(&mut d, &self.locks, &new_locks);
            diff = d;
            let candidate: Value = match serde_json::to_value(&effective) {
                Ok(v) => v,
                Err(e) => return (500, Value::String(e.to_string()), None),
            };
            let reported: Vec<(String, serde_yaml::Value)> = diff
                .1
                .iter()
                .filter_map(|seg| y.get(seg).map(|v| (seg.clone(), v.clone())))
                .collect();
            (candidate, c, reported, new_locks, lock_changed)
        };
        let unchanged = diff.0.is_empty() && diff.1.is_empty() && diff.2.is_empty();
        if unchanged && !force {
            return (
                200,
                serde_json::json!({
                    "unchanged": true,
                    "generation": self.reload_generation,
                    "applied": [],
                    "restart_pending": [],
                    "kept_listener": [],
                }),
                None,
            );
        }
        if !self.dsn_mode
            && let Err(e) = serve_cmd::admission_gate(&next_cfg)
        {
            return (400, Value::String(e), None);
        }
        let new_target = next_cfg.server.effective_worker_processes();
        let rollout_id = if let Some(store) = &self.store {
            // reload 触发（patch 为空）且已有 staged 账 → 沿用既有 rollout_id，
            // 成功后 commit 清账；否则为本次 patch 新开账（无待写段则不开账）。
            match staged_rollout_slot.take() {
                Some(ro) => Some(ro),
                None => {
                    if patch.is_empty() {
                        None
                    } else {
                        match store.stage_sections(None, &patch, actor).await {
                            Ok(ro) => Some(ro),
                            Err(e) => return (409, Value::String(e), None),
                        }
                    }
                }
            }
        } else {
            None
        };
        let prev_doc = self.doc.clone();
        let prev_cfg = match cfg_from_doc(&prev_doc, &self.config_dir, &self.args, self.dsn_mode) {
            Ok(v) => v,
            Err((c, m)) => return (c, Value::String(m), None),
        };
        let prev_target = self.target_workers;
        // YAML 纯 pending 变更：生效文档无候选差异 → 跳过物理换代（worker 与授权面
        // 保持原样），只推进代际并上报；DSN 模式恒走完整换代。
        // force=true（v0.2.8）：恒物理换代——「重启业务子进程」接口语义（spec 验收 2）。
        let effective_same = !force && !self.dsn_mode && candidate == self.doc && !lock_changed;
        let rollout = if effective_same {
            Ok(None)
        } else {
            self.roll_slots(&candidate, &next_cfg, new_target, caller, events_tx, events)
                .await
        };
        let (status, body, held_out) = match rollout {
            Ok(held_caller) => {
                if let (Some(store), Some(ro)) = (&self.store, &rollout_id)
                    && let Err(e) = store.commit_rollout(ro).await
                {
                    return (500, Value::String(e), held_caller);
                }
                for (seg, v) in &reported_pending {
                    self.pending_reported.insert(seg.clone(), v.clone());
                }
                if !effective_same {
                    for slot in self.slots.iter().flatten() {
                        let _ = write_frame(
                            &mut *slot.writer.lock().await,
                            &SupToWorker::Commit {
                                value_doc: candidate.clone(),
                                pending_cleared: true,
                            },
                        )
                        .await;
                    }
                }
                self.previous_doc = Some(prev_doc);
                self.doc = candidate;
                self.cfg = next_cfg;
                self.target_workers = new_target;
                self.locks = new_locks;
                self.reload_generation += 1;
                let forced_empty = force && unchanged;
                (
                    200u16,
                    serde_json::json!({
                        "unchanged": false,
                        "applied": if forced_empty { Vec::<String>::new() } else { diff.0 },
                        "restart_pending": diff.1,
                        "kept_listener": diff.2,
                        "generation": self.reload_generation,
                        "rollout_complete": true,
                        "rollout_id": rollout_id,
                        "workers": new_target,
                    }),
                    held_caller,
                )
            }
            Err(e) => {
                if let Some(store) = &self.store {
                    let _ = store.revert_pending().await;
                }
                self.pending_doc = Some(prev_doc.clone());
                // 回滚换代沿用 caller：调用方槽最后替换、held 返回给 run 循环——
                // 先写响应再排空（曾因 caller=None 截断在途 HTTP 响应）。
                let rollback_held = self
                    .roll_slots(&prev_doc, &prev_cfg, prev_target, caller, events_tx, events)
                    .await;
                self.pending_doc = None;
                (500, Value::String(e), rollback_held.ok().flatten())
            }
        };
        (status, body, held_out)
    }
}
