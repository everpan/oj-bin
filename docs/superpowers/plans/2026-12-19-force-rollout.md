# supervisor force 恒物理换代 + manifests 锁 diff 实现计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** YAML supervisor 模式下装模块（manifests.yaml 变化）也能经 `POST /v1/api/_system/config?force=1` 触发 worker 滚动换代，`applied` 含 `±name@ver`，消除「装完模块手动重启」。

**Architecture:** supervisor `apply_patch` 增加 manifests 锁快照基线（boot 算一次、换代/回滚成功臂刷新）；config diff 后并入锁 diff（复用单进程侧 `release_locks`/`lock_diff`）；`force=true` 加进 `effective_same` 否定项使 YAML 模式恒物理换代。DSN 分支 candidate cfg 先 `fold_cli_mounts` 保证锁路径口径一致。

**Tech Stack:** Rust（tokio current_thread supervisor + IPC 帧协议）、axum HTTP、子进程 e2e（`env!("CARGO_BIN_EXE_oj")`）。

**Spec:** `docs/superpowers/specs/2026-12-19-force-rollout-design.md`（含三方评审与 builder check 裁决表——实现前必读）

## Global Constraints

- 一律 `--release`：`cargo test --release`、`cargo clippy --release`；禁裸 `cargo test`/`cargo clippy`（CLAUDE.md）。
- cargo test 接管道必须先 `set -o pipefail`；任何时刻不并发两个 cargo 命令（memory: cargo-test-pipeline-exit-codes）。
- HTTP 响应形状**零新增键**（`workers` 不进 HTTP；`outcome_response` 不动）。
- `unchanged=true` 幂等契约保持：非 force 且 config 与锁双双未变 → 200 short-circuit 不滚。
- 特权段（platform/fs）回退逻辑（`rollout.rs:246-257`）与 `pending_reported` 去重（`rollout.rs:260`）不动。
- `roll_slots` 本体（N+1/3 重试/回滚/held-caller）零改动。
- 提交尾行：裸行 `unix@vip.qq.com ai`（memory: no-co-authored-by-trailer）。
- CHANGELOG 按「下一版（未发布）」节追加，本计划**不递增版本号、不打标签**。

## Review Focus

1. **URL api 挂载重发布且 doc 未变** → 锁快照已排除，不自动检测；期望调用方显式 force 兜底。pin: Task 1 单测（URL 条目被滤、不触 materialize）。
2. **dev(TS) 挂载装模块** → 不走锁换代（per-request mtime 即时生效）；期望行为保留。pin: Task 1 单测（ts 条目跳过）。
3. **DSN + CLI 挂载站点非 force reload** → 若漏 fold 会导致锁路径键不一致、恒 changed 假报 `±name@ver`。pin: Task 5 e2e。
4. **幂等回归**（config 与锁全未变 + 非 force）→ `unchanged=true`、不滚、pid 不变。pin: Task 3 e2e 步骤 9。
5. **装到一半被调用** → manifests 坏 = 预检 400 不滚；模块树缺 = 滚后回滚 500、旧代码持续服务。pin: Task 4 两腿。

---

### Task 1: 锁 diff 纯函数 `apply_lock_diff` + `release_locks` 提权与 URL 过滤

**Files:**
- Modify: `oj/src/serve_cmd/hot_reload.rs`（`release_locks` 约 492 行、`do_reload` 约 257-264 行）
- Modify: `oj/src/app/mounts.rs`（`resolve_mounts` 约 171 行）+ `oj/src/app.rs` re-export 处
- Test: `oj/src/serve_cmd/serve_cmd_tests.rs`

**Interfaces:**
- Consumes: 既有 `locks_changed`/`lock_diff`（`hot_reload.rs:465/512`，已 `pub(crate)`）；`only_js::config::is_http_url`（`src/config.rs:98`）；`MountConf: Clone`（`src/config.rs:68`）。
- Produces（Task 2 消费）:
  - `pub(crate) type LockSnapshot = HashMap<PathBuf, BTreeMap<String, String>>;`（hot_reload.rs，替换文件内 4 处内联拼写）
  - `pub(crate) fn apply_lock_diff(diff: &mut (Vec<String>, Vec<String>, Vec<String>), old: &LockSnapshot, new: &LockSnapshot) -> bool` —— 锁变化时把 `lock_diff(merged_old, merged_new)` 追加进 `diff.0`，返回锁是否变化
  - `pub(crate) fn release_locks(cfg: &Config, config_dir: &Path) -> Result<LockSnapshot, String>` —— 原 `fn` 提 `pub(crate)`，**内部过滤 URL api 挂载**（`m.api` 为 http URL 的条目不进锁快照、不触 materialize）
  - `pub(crate) fn resolve_mount_list(mounts: &[MountConf], config_dir: &Path) -> Result<Vec<ResolvedMount>, String>`（mounts.rs；`resolve_mounts(cfg, dir)` 改为委托 `resolve_mount_list(&cfg.mounts, dir)`，其余调用方不动；`app.rs` 的 re-export 处同步加 `resolve_mount_list`）

- [ ] **Step 1: 写失败测试**（`serve_cmd_tests.rs`，沿用 given/when/then 命名）
  - `given_lock_change_when_apply_lock_diff_then_applied_gains_pm_name_at_ver`：old `{ping:0.1.0}` → new `{ping:0.2.0}`，断言返回 `true` 且 `diff.0 == ["-ping@0.1.0", "+ping@0.2.0"]`
  - `given_identical_locks_when_apply_lock_diff_then_false_and_no_entries`
  - `given_url_api_mount_when_release_locks_then_url_excluded_without_materialize`：`Config::default()` 挂一条 `api: "http://127.0.0.1:1/x"`（+`sha256`）与一条本地目录 api → `release_locks` 返回 Ok 且只含本地条目（URL 若被 resolve 会因连接失败 Err——Ok 即证明已滤）
  - `given_ts_mount_when_release_locks_then_skipped`：src 形态目录（无 manifests.yaml → ts=true）→ 返回空 map
- [ ] **Step 2: 跑测试确认失败**：`cargo test --release -p oj serve_cmd_tests 2>&1 | tail -5`（先 `set -o pipefail`）——预期编译错误 `apply_lock_diff`/`release_locks` 未定义或私有
- [ ] **Step 3: 实现**——`resolve_mount_list` 拆分 + `resolve_mounts` 委托；`release_locks` 提权 + URL 过滤（`cfg.mounts.iter().filter(...).cloned()` 后走 `resolve_mount_list`）；新增 `apply_lock_diff`（体内复用 `locks_changed`/`lock_diff`，merged 逻辑从 `do_reload:257-264` 移入）；`do_reload` 改调 `apply_lock_diff`（DRY，行为不变）
- [ ] **Step 4: 跑测试确认通过** + `cargo clippy --release -p oj --all-targets -- -D warnings` 干净
- [ ] **Step 5: Commit** `refactor(supervisor): 锁 diff 纯函数 apply_lock_diff 与 release_locks URL 过滤（供换代集成）`

### Task 2: supervisor 锁基线与 apply_patch 集成

**Files:**
- Modify: `oj/src/supervisor/mod.rs`（`Supervisor` 字段约 131-158 行；boot 约 263-304 行）
- Modify: `oj/src/supervisor/rollout.rs`（YAML 分支约 225-280 行；`effective_same` 约 328 行；成功臂约 345-361 行）
- Modify: `oj/src/supervisor/config_ops.rs`（Rollback 成功臂约 309-313 行）

**Interfaces:**
- Consumes: Task 1 的 `serve_cmd::release_locks` / `serve_cmd::apply_lock_diff` / `LockSnapshot`
- Produces: `Supervisor.locks: LockSnapshot`（私有字段；语义 = 当前生效代 manifests 锁快照）

- [ ] **Step 1: 集成实现**（本任务无独立单测——apply_patch 需完整 listener + worker，验收归 Task 3-5 e2e；Task 1 纯函数已测）
  - `mod.rs` `Supervisor` 加字段 `locks: LockSnapshot`；boot 在 `admission_gate(&cfg)`（约 274 行）后：`release_locks(&cfg, &config_dir)` 失败 → `eprintln!("warn: lock baseline resolve failed (empty baseline, first reload self-heals): {e}")` + 空表（best-effort，spec 裁决 #2）
  - `rollout.rs` `apply_patch`：两分支的产出从 3 元组扩为 5 元组 `(candidate, next_cfg, reported_pending, new_locks, lock_changed)`——
    - YAML 分支：在 `let mut c = ecfg;` + fold（约 267 行）之后算 `new_locks`（Err → `(400, format!("manifests: {e}"), None)`），对 `d` 调 `apply_lock_diff(&mut d, &self.locks, &new_locks)` 得 `lock_changed`（置于 `d.1.retain` 去重之后、`diff = d` 之前）
    - DSN 分支：`build_candidate_doc` 产出的 cfg **先 `fold_cli_mounts`**（Err → `(400, e, None)`）再 `release_locks`；`diff_configs` 结果先落局部 `dd`、`apply_lock_diff(&mut dd, ...)` 后再 `diff = dd`（spec 裁决 #1）
    - `unchanged` 判定（约 281 行）不变——锁 diff 已并入 `diff.0`
    - `effective_same`（约 328 行）改为 `!force && !self.dsn_mode && candidate == self.doc && !lock_changed`
    - 成功臂（约 360 行 `self.target_workers = new_target;` 后）加 `self.locks = new_locks;`
  - `config_ops.rs` Rollback 成功臂：`self.cfg = prev_cfg;` 后 `match release_locks(&prev_cfg, &self.config_dir) { Ok(l) => self.locks = l, Err(e) => tracing::warn!(...) }`（spec 裁决 #6；需补 `use crate::serve_cmd` 或全路径）
- [ ] **Step 2: 既有测试回归**：`set -o pipefail; cargo test --release -p oj 2>&1 | tail -8`——全部通过（含 supervisor_windows.rs 编译、config_api_e2e）
- [ ] **Step 3: clippy** `-p oj --all-targets` 干净
- [ ] **Step 4: Commit** `feat(supervisor): manifests 锁 diff 并入 apply_patch 与 force 恒物理换代`

### Task 3: e2e——release 装模块 force reload 即换代 + applied 契约 + 幂等回归

**Files:**
- Modify: `oj/tests/supervisor_unix.rs`（沿用 `TmpDir`/`Guard`/`child_pids`/`wait_http`/探针模式）

**Interfaces:**
- Consumes: Task 2 的 supervisor 集成；`oj build` 产 dist 布局（`dist/manifests.yaml` + `dist/<module>-<version>/{manifest.yaml,routes.js,api.js}`）

- [ ] **Step 1: 写失败测试** `given_release_dist_when_module_upgraded_then_force_reload_rolls_and_reports_applied`
  - 夹具：src 树（`ping/manifest.yaml` v0.1.0 + `api.ts` 返回 `{mark:'code-v1'}`）→ `Command oj build -d src -o dist`；`write_yaml_config`（workers=2、reload_api:true）mounts 指向 dist；boot supervisor `-c config.yaml`
  - Given 探活 `code-v1`、集齐 `old_pids`（2 个）；起零丢请求探针（照抄 `supervisor_unix.rs:307-319`）
  - When：manifest 版本升 0.2.0 + `api.ts` 改 `code-v2` → 再 `oj build`（同一 dist）→ `POST /v1/api/_system/config?force=1`（空 body）
  - Then：响应 200、`body["data"]["applied"]` 含 `"+ping@0.2.0"`；pid 全新（2 个且与 old_pids 不相交）；探活 `code-v2`；探针零丢
  - 又 When（验收 5）：升 0.3.0 + build → `POST` **不带 force** → 200 且 applied 含 `"+ping@0.3.0"`、pid 再滚、探活 `code-v3`
  - 又 When（验收 4/Review Focus 4）：不发任何变更 `POST`（非 force）→ `body["msg"]=="unchanged"` 且 pid 与上一步相同
- [ ] **Step 2: 跑测试确认失败**：`cargo test --release -p oj --test supervisor_unix given_release_dist 2>&1 | tail -5`——预期 applied 为空断言失败（Task 2 前行为）或直接通过（若 Task 2 已集成，则本步为确认性绿灯，如实记录）
- [ ] **Step 3: 跑测试确认通过**
- [ ] **Step 4: Commit** `test(supervisor): release 装模块 force reload 换代 e2e（applied 契约 + 幂等回归）`

### Task 4: e2e——失败两腿（预检 400 / 装配失败回滚 500）

**Files:**
- Modify: `oj/tests/supervisor_unix.rs`

**Interfaces:**
- Consumes: Task 3 的夹具模式；release 装配急切性（`worker_init.rs:384-435`：manifest.yaml/routes.js 缺失 = 装配 Err）

- [ ] **Step 1: 写测试**（两个独立 fn）
  - `given_broken_manifests_when_force_reload_then_pre_flight_400_and_no_roll`（验收 4a）：健康 boot 后把 `dist/manifests.yaml` 覆写为非法 YAML → `POST ?force=1` → **400**、pid 与 boot 时相同、探活仍 `code-v1`
  - `given_module_dir_incomplete_when_force_reload_then_rollback_500_and_old_serves`（验收 4b）：健康 boot（v0.1.0）→ 升 0.2.0 + build → **删 `dist/ping-0.2.0/manifest.yaml`** → `POST ?force=1` → **500**、pid 仍为 boot 集合（旧 worker 恢复）、探活仍 `code-v1`（回滚语义；断言轮询 deadline 放宽到 90s——重试×2 轮 + drain 有界耗时）
- [ ] **Step 2: 跑测试确认通过**（Task 2 实现后此为回归钉；如失败先查预检错误码映射）
- [ ] **Step 3: Commit** `test(supervisor): manifests 预检 400 与装配失败回滚 500 e2e`

### Task 5: e2e——DSN + CLI 挂载折叠一致性（builder check #1 钉死）

**Files:**
- Modify: `oj/tests/supervisor_unix.rs`

**Interfaces:**
- Consumes: Task 3 夹具模式；`supervisor_unix.rs:113-217` respawn 测试的 DSN boot 形态（`-c sqlite://...` + `--api-path` + `OJ_CONFIG_DIR`）

- [ ] **Step 1: 写测试** `given_dsn_mode_when_module_upgraded_then_force_reload_reports_applied`
  - 夹具：同 Task 3 的 src/dist，config.yaml（含 mounts）置于 config_dir，boot `-c sqlite://<tmp>/cfg.db --api-path dist`（首次启动从 config.yaml 导入 _oj_config）
  - When：升 0.2.0 + build → `POST ?force=1`
  - Then：200、applied 含 `"+ping@0.2.0"`、pid 全新、探活 `code-v2`（若 DSN 分支漏 fold，锁路径键不一致 → applied 恒假报/空——本测试红）
- [ ] **Step 2: 跑测试确认通过**
- [ ] **Step 3: Commit** `test(supervisor): DSN 模式 CLI 挂载折叠下装模块换代 e2e`
- [ ] 注：Windows 腿不在本计划（本机 Darwin 无法验证命名管道路径）；新 e2e 均在 `#![cfg(unix)]` 文件内，CI 矩阵既有 `supervisor_windows.rs` 不受影响——此差异登记 Task 6 文档。

### Task 6: 文档四件套 + CHANGELOG + devkit 产物 + 全量门禁

**Files:**
- Modify: `CHANGELOG.md`（顶部「下一版（未发布）」节，格式照 v0.2.7 条目）
- Modify: `docs/devkit/api-manual.md`（`_system/config` 章节 + 错误/限制表）
- Modify: `docs/devkit/SKILL.md`（陷阱速查）
- Modify: `docs/devkit/scenarios.md`（场景 35 市场安装闭环补 supervisor 形态）
- Modify: `docs/devkit/README.md`（能力清单对齐）

**Interfaces:**
- Consumes: 全部前置任务的用户可见行为

- [ ] **Step 1: 写文档**（内容要点——自洽自包含，与行为逐条对齐）
  - api-manual：① force=1 / `server.reloadConfig(true)` 在 supervisor 形态 = 「重启业务子进程」接口（YAML 零变更也恒换代，与 DSN/单进程对齐）；② `applied` 含 manifests `±name@ver`（supervisor 形态此前恒空）；③ 错误/限制表新增 4 行：URL api 挂载不进锁快照（重发布需显式 force）、dev(TS) 挂载不经锁换代（mtime 即时生效）、manifests 预检失败 400 不换代、模块树不完整 500 回滚旧代；④ supervisor 形态 `GET _system/config` 无 `modules` 键（差异登记）
  - SKILL 陷阱速查：「装完模块还要手动重启？」→ force=1 即换代；「unchanged 是幂等成功不是失败」契约不变；staged CAS 段随 reload/force 连带提交
  - scenarios：场景 35 补 supervisor 形态走查（reload 即换代、无需手动重启、半成品契约=文件落盘后调）
  - README：能力/版本清单同步
  - CHANGELOG「下一版（未发布）」：feature 条目 + 限制条目，注明未打标签
- [ ] **Step 2: devkit 产物归置与契约校验**：`cargo xtask build` → `set -o pipefail; cargo test --release -p xtask 2>&1 | tail -5`（devkit 契约用例绿灯）
- [ ] **Step 3: 全量门禁**：`set -o pipefail; cargo test --release --workspace 2>&1 | tail -8` 全绿；`cargo clippy --release --workspace --all-targets -- -D warnings` 干净；`cargo fmt --check` 干净
- [ ] **Step 4: Commit** `docs(devkit): force 恒物理换代与锁 diff 用户可见变更四件套 + CHANGELOG`
