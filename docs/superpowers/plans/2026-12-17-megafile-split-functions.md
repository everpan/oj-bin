# 巨型函数相位拆分专项 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 完成第一轮遗留专项：拆分 4 个巨函数（`assemble_backend` / `with_dbs_and_loader` / `build_select_stmt` / `op_db_query_build`），顺带消除 `StableState`/`Extras` 双份装配与错误 trace 复制的 DRY 冗余，并收窄 `query`/`app` 子模块可见性。

**Architecture:** 纯提取式相位函数（同 `from_config_as_worker` → `worker_init.rs` 四相位手法）；`StableState` 新增 `from_extras` 单一构造点供 `run_chain.rs` 与 `app/assemble.rs` 共用；可见性收窄为 `pub(super)` + 子模块显式 `use`。

**Tech Stack:** Rust workspace（deno_core bridge / axum serve / sea_query）。

**Spec:** `docs/superpowers/specs/2026-12-17-megafile-split-design.md`（第一轮设计稿，本计划落实其 §③④⑤ 遗留项）

## Global Constraints

- 只用 release：`cargo build/test/clippy --release`；禁止 debug。
- 管道跑 cargo 必须 `set -o pipefail`；任何时刻不得并发两个 cargo 命令。
- 门禁：`cargo fmt --check`；`cargo clippy --release --workspace --all-targets -- -D warnings`；`cargo test --release -p only-js -p oj` 逐任务对账；Task 5 收尾 `cargo test --release --workspace`。
- 纯提取不改行为/报错文案/公开签名；既有测试正文一字不改（仅允许在 `query_tests.rs`/`app_tests.rs` 等补 `use` 行并逐条登记）。
- 生产代码 DRY 合并点（`StableState::from_extras`、`trace_query_error`/`rollback_owned`）逐点登记进设计稿实现记录。
- 全批次完成、终审修复并全绿后单次提交（尾行裸行 `unix@vip.qq.com ai`）。

## Review Focus

1. **错误路径语义漂移**：`op_db_query_build` 的 LastId 回滚/提交失败回滚、错误 trace 的 `err_meta_of` 结构化码透传、超时臂差异（Tx 不叠超时）→ Task 2 提取时逐字保留，`query` 138 用例 + `only-js` 全量 1351 钉住。
2. **`StableState` 与 `Extras` 字段错配**：`assemble_backend` 原手写 `StableState` 中 `work: Some(work_mgr)` 与闭包内 `work: work_slot.get().and_then(Weak::upgrade)` 的差异 → Task 3 模板克隆后显式覆盖 `work`，`only-js` 1351 + `oj` 全量 e2e（含 worker plane）钉住。
3. **`make_bridge_of` 闭包捕获时序**：`reload_slot`/`dispatch_slot`/`assembly_slot`/`chrome_mgr` 等 Arc 须与 `StableState` 同一指针 → Task 3 用同一 `Extras` 模板克隆，检查 Arc 指针同一性。
4. **可见性收窄误删调用点**：`escape_like`/`lookup`/`to_qv`/`build_sql`/`value_to_json`（bridge 兄弟模块）与 `resolve_mounts`（serve_cmd）须保持 `pub(crate)` → Task 5 workspace clippy `--all-targets` 编译即证。

---

### Task 1: 拆 `src/bridge/query/select.rs` 的 `build_select_stmt`（339 行）

**Files:**
- Modify: `src/bridge/query/select.rs`
- Test: `src/bridge/query_tests.rs`（不动）

**Interfaces:**
- Consumes: `ColCtx`/`TableSrc`/`Build`/`cond_expr`/`cond_expr_having`/`check_alias`/`validate_nested`。
- Produces: `build_select_stmt(req, bx, depth, insert_src) -> Result<SelectStatement, JsErrorBox>` 签名不变；新增私有相位 `resolve_select_ctx`、`apply_select_columns`、`apply_select_joins`、`apply_select_tail`。

- [ ] **Step 1: 基线**：`set -o pipefail; cargo test --release -p only-js query 2>&1 | grep 'test result'` → 预期 138 passed。
- [ ] **Step 2: 提取四相位**：
  - `resolve_select_ctx<'a>(req: &'a QueryReq, bx: Build<'a>) -> Result<ColCtx<'a>, JsErrorBox>`：CTE 闭包/ctes 集合/base 解析/join_defs 自 join 与空 on 校验（L24-76）。
  - `apply_select_columns(q, req, ctx, bx, depth, insert_src, agg_aliases) -> Result<(), JsErrorBox>`：star 校验、空列展开、`ColSpec` 五分支（L77-238）。
  - `apply_select_joins(q, req, ctx) -> Result<(), JsErrorBox>`：from_or_as + joins ON/tenant_id（L242-274）。
  - `apply_select_tail(q, req, ctx, bx, depth, agg_aliases) -> Result<(), JsErrorBox>`：where/group_by/having/order_by/limit/offset/unions（L275-350）。
- [ ] **Step 3: 门禁**：fmt → clippy workspace `-D warnings` → `-p only-js query` 138 passed。
- [x] **Step 4: 记录**：设计稿实现记录 ③ 更新。

### Task 2: 拆 `src/bridge/query/verb.rs` 的 `op_db_query_build`（315 行）与 `build_statement`（200 行）

**Files:**
- Modify: `src/bridge/query/verb.rs`
- Test: `src/bridge/query_tests.rs`（不动）

**Interfaces:**
- Produces: `op_db_query_build` / `build_statement` 签名不变；新增私有结构 `PreparedQuery`（持 `sql`/`params`/`route`/`alias`/`applied`/`quota`）与 `OpenedExec<'a>`（持 `exec: Exec<'a>`/`in_tx`/`arm_timeout`/`cancelled`）；私有函数 `prepare_query_build`、`open_query_exec`、`execute_query_route`、`settle_query_quota`；`build_statement` 拆 `build_insert_stmt`/`build_update_stmt`/`build_delete_stmt`。

- [ ] **Step 1: 提取 `build_statement` 按动词分派**：`build_insert_stmt`（含 fromSelect/values/orIgnore/returning，L278-389）、`build_update_stmt`（L390-421）、`build_delete_stmt`（L422-443）；主函数留 validate_verb + match。
- [ ] **Step 2: 提取 `op_db_query_build` 四相位**：
  - `prepare_query_build(state, req: &mut QueryReq) -> Result<PreparedQuery, JsErrorBox>`：registry/guards/truncate/db_policy intent/apply_tenant_guard/normalize_limit/dialect/build_statement/exec_route。
  - `open_query_exec(state, db, route) -> Result<OpenedExec<'_>, JsErrorBox>`：resolve_target + Pool/Owned/Tx 三臂（含 attached_deadline）+ quota/timeout/ByteMeter。
  - `execute_query_route(state, &opened, &prepared, returning, meter) -> Result<Value, JsErrorBox>`：Rows/LastId/Affected 三臂；提取 `rollback_owned(ex)` 与 `trace_query_error(...)` 消除三处复制粘贴。
  - `settle_query_quota(state, out: &mut Result<Value, JsErrorBox>, meter, quota, alias, applied)`：字节触顶 fail/truncate、`sanitize_js_numbers`、`X-OJ-Row-Limit`。
- [ ] **Step 3: 门禁**：fmt → clippy workspace `-D warnings` → `-p only-js query` 138 passed。
- [x] **Step 4: 记录**：设计稿实现记录 ③ 更新。

### Task 3: `StableState::from_extras` 单一构造点（拆 `with_dbs_and_loader` 与 `assemble_backend` 重复段）

**Files:**
- Modify: `src/bridge/state.rs`（新增 `impl StableState { pub fn from_extras(...) -> Arc<Self> }`）
- Modify: `src/bridge/run_chain.rs:60-254`
- Modify: `oj/src/app/assemble.rs:1134-1396`

**Interfaces:**
- Produces: `StableState::from_extras(dbs, kv, loader, registry, extras: &Extras) -> Arc<Self>`（当 `extras.assembly` 为 Some 时 `registry` 不参与，与原逻辑一致）；`with_dbs_and_loader` 与 `assemble_backend` 共用之。

- [ ] **Step 1: 在 `state.rs` 实现 `StableState::from_extras`**：将 `with_dbs_and_loader` L74-239 的 extras 回退/克隆与 `StableState` 字面量原样迁入（`pub` 字段克隆，行为等价）。
- [ ] **Step 2: 改 `with_dbs_and_loader`**：保留 `default` 键兜底 → `StableState::from_extras` → `install_mail_deliver` → `KillSwitch::spawn` → `RuntimePool::new`（函数缩至 ~35 行）。
- [ ] **Step 3: 改 `assemble_backend` 尾段**：在 `work_slot`/`chrome_mgr` 就绪后构造一次 `extras_template: Extras`（含 `assembly: Some(assembly_slot.clone())` 等全部字段）；`make_bridge_of` 闭包克隆模板并设 `tasks_flag` 与 `work`；`work_mgr` 建成后 `let mut extras = extras_template; extras.work = Some(work_mgr.clone()); let stable = StableState::from_extras(dbs, kv, Some(loader), registry, &extras);`（替换原 76 行手写 `StableState`）。注意 `assembly_slot`/`reload_slot`/`dispatch_slot` 用克隆传入模板，外层仍保留所有权。
- [x] **Step 4: 门禁**：fmt → clippy workspace `-D warnings` → `-p only-js` 1351 passed → `-p oj` 全量对账。
- [ ] **Step 5: 记录**：设计稿实现记录 ④⑤ 更新（DRY 合并点）。

### Task 4: 拆 `oj/src/app/assemble.rs` 的 `assemble_backend`（804 行）

**Files:**
- Modify: `oj/src/app/assemble.rs`

**Interfaces:**
- Produces: `assemble_backend` 公开签名不变；拆四相位函数（私有）：
  1. `assemble_plugins_and_kv(cfg, top, config_dir, profiles, ts, quiet) -> Result<PluginsAndKv, String>`（L621-742：redis warn/loader/ext_boot/plugins/oj_info/kv/es/generic+mgmt+predict+vector 轴与校验）
  2. `assemble_data_plane(cfg, profiles, config_dir, trees, base, module_index, fs/fs_grant 输入) -> Result<DataPlane, String>`（L743-825：blobs/fs/dbs+redirect/query_limits/ownership/sql_guard/schema+modules/platform_grants/auth/jwt/oidc/sso）
  3. `assemble_messaging(cfg, profiles, registries, bus_vtable, kv_distributed) -> Result<Messaging, String>`（L826-898：bus 选择/rooms_cluster gate+relay/mail+install_deliver/ldap/mq）
  4. `assemble_policy_registries(cfg, registries, config_dir, quiet) -> Result<PolicyRegs, String>`（L899-1088：vars/db_access/db_client/db_session/audit+AuditStore+TxSession/exec/export/import/db_backend/secret_keys/blob_dynamic/client_dbs/db_access_rt）

- [ ] **Step 1: 按四相位提取**（用小型 phase struct 收参/返参，避免新增 `too_many_arguments`）；主函数保留四相位调用 + 槽位/`extras_template`/`make_bridge_of`/`work_mgr`/`StableState::from_extras`/`Backend` 返回（目标 ≤150 行）。
- [ ] **Step 2: 门禁**：fmt → clippy workspace `-D warnings` → `set -o pipefail; cargo test --release -p oj 2>&1 | grep 'test result'` 条数与基线一致。
- [ ] **Step 3: 记录**：设计稿实现记录 ④ 更新。

### Task 5: `pub(crate)` 可见性收窄 + 全量门禁 + 提交

**Files:**
- Modify: `src/bridge/query.rs`、`src/bridge/query/*.rs`、`src/bridge/query_tests.rs`（如需补显式 `use`）
- Modify: `oj/src/app.rs`、`oj/src/app/*.rs`、`oj/src/app_tests.rs`、`oj/src/app_assembly_tests.rs`、`oj/src/app_prewarm_boot_tests.rs`、`oj/src/app_mq_assembly_tests.rs`（如需补显式 `use`）
- Modify: `docs/superpowers/specs/2026-12-17-megafile-split-design.md`

- [x] **Step 1: 收窄 `query/`**：兄弟模块内部互引与测试专用项改 `pub(super)`，子模块直接 `use super::types::*` 等（不再经根文件 glob 中转）；仅 `escape_like`、`lookup`、`to_qv`、`build_sql`、`value_to_json` 保留 `pub(crate)`（外部兄弟模块在用），`op_db_query_build`/`op_db_query_sql`/`QueryLimits` 保持 `pub`；删除 `query.rs` 的 `#[allow(unused_imports)] pub(crate) use ...::*`。
- [x] **Step 2: 收窄 `app/`**：子模块内部项改 `pub(super)`；仅 `resolve_mounts` 保留 `pub(crate)`（`serve_cmd` 在用），5 个 `pub use` 保持 `pub`；删除 `app.rs` 的 `#[allow(unused_imports)] pub(crate) use ...::*`，测试文件所需项补显式 `use`（逐条登记）。
- [x] **Step 3: 全量门禁**：`cargo fmt --check` → `cargo clippy --release --workspace --all-targets -- -D warnings` → `set -o pipefail; cargo test --release --workspace 2>&1 | grep -E 'test result|error'`（汇总条数 ≥ 基线 2450）。
- [x] **Step 4: 独立上下文终审**（subagent whole-branch review）：Critical/Important 一轮修复（RED→GREEN + 全量绿）。
- [ ] **Step 5: 单次提交**（分支 `refactor/megafile-split-1`，尾行裸行 `unix@vip.qq.com ai`）。
