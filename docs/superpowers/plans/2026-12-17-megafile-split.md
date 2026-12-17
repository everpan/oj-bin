# 巨型文件拆分（第一轮 5 文件）Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 按设计稿拆分 5 个最重的生产文件，行为零漂移、pub 路径不变、消灭 `too_many_lines` 压制点。

**Architecture:** 纯提取式重构：`foo.rs` + `foo/` 子模块目录，`pub use` 维持既有路径；行为用既有场景用例钉住（② 另加 MinIO 真实腿），逐文件过三门禁。

**Tech Stack:** Rust workspace（deno_core bridge / axum serve / cdylib 插件），sea_query，object_store。

**Spec:** `docs/superpowers/specs/2026-12-17-megafile-split-design.md`（裁决记录以该稿为准）

## Global Constraints

- 只用 release：`cargo build/test/clippy --release`；禁止裸 `cargo test` / `cargo clippy`。
- 管道跑 cargo 必须 `set -o pipefail`；任何时刻**不得并发两个 cargo 命令**。
- 三门禁：`cargo fmt --check`；`cargo clippy --release --workspace --all-targets -- -D warnings`；`cargo test --release -p <crate>`，全部完成后 `cargo test --release --workspace` 收尾一次。
- **不提交**：全过程中不执行任何 `git commit`；完成后统一汇报，由用户决定。
- 拆分 = 移动 + `pub use`；不改逻辑、不改报错文案；测试正文一字不改——**唯一例外**：搬迁导致 `use`/`super::` 路径解析失败时，允许只改 use 前缀行并逐条登记进实现记录。
- 红线照旧：`bootstrap.js` 7-bit ASCII 不碰；`panic="unwind"` 不动；`!Send` 池留在 current_thread；不碰 `shims/vendor_buffer.js`、`sample/global.d.ts`。
- 提交尾行格式（届时用）：裸行 `unix@vip.qq.com ai`。

## Review Focus（按可能性排序，均由对应任务的门禁步骤钉住）

1. **测试 `use`/`super::` 解析破裂**（声明随主体搬迁后 super 语义变化）→ 每任务门禁跑 `-p <crate>` 测试，编译期即红。
2. **pub 路径漂移**（如 `query::to_qv`、`db_import::parse` 的 crate 外/兄弟模块调用点断链）→ 每任务 `cargo clippy --release --workspace --all-targets -- -D warnings`；Task 6 收尾 grep 外部调用点核对。
3. **② versioning 行为漂移** → `real_versions_view` 等 5 条 `real_*` 腿，MinIO 拆分前后各跑一次，条数对账。
4. **⑤ `StableState` 注入时序破坏**（命名注册表须在首次 run 前注入，`Arc::get_mut` panic）→ `mod_tests.rs` 全量 + `cargo test --release -p oj` e2e 抽腿。
5. **搬迁引发的 clippy 新告警**（use 排序、可见性、dead_code）→ 每任务 clippy `-D warnings`。

---

### Task 1: ① 拆 `src/bridge/db_import.rs`（试点，机械搬迁）

**Files:**
- Modify: `src/bridge/db_import.rs`（保留主体，L352-882 与 L891-1104 移出）
- Create: `src/bridge/db_import/parse.rs`（← `pub mod parse` 整块）、`src/bridge/db_import/render.rs`（← `pub mod render` 整块）
- 测试文件四个不动：`src/bridge/db_import_{tests,render_tests,op_tests,consumer_tests}.rs`

**Interfaces:**
- Produces: `db_import::parse::*` 与 `db_import::render::*` 路径不变（`pub mod parse;` 声明替代 inline 块）。

- [ ] **Step 1: 基线**（已验证，重跑确认）：`set -o pipefail; cargo test --release -p only-js db_import 2>&1 | tail -5` → 预期 `45 passed; 0 failed`。
- [ ] **Step 2: 建 `db_import/` 目录**，将 L352-882（`pub mod parse { ... }`）整体剪切入 `db_import/parse.rs`（去掉外层 `pub mod parse { }` 包裹，保留块内全部内容与缩进改平）；同法 L891-1104 → `db_import/render.rs`。
- [ ] **Step 3: 原位替换**：db_import.rs 中两处 inline 块替换为 `pub mod parse;` / `pub mod render;`（带原有 doc 注释若有）。四处 `#[cfg(test)] #[path=...] mod` 声明**留在 db_import.rs 原位不动**；若测试文件 `use` 路径因此断裂，只改 use 前缀行并登记。
- [ ] **Step 4: `op_db_import`（L1193-1467）拆相位**：按现函数内的天然分段（打开源与读窗口 / 逐 chunk 摄取 / finish 汇总）提为私有函数，签名随实现命名，行为与顺序零改动；函数头若有 `#[allow(clippy::too_many_lines)]` 一并删除。
- [ ] **Step 5: 门禁**：`cargo fmt` → `set -o pipefail; cargo clippy --release --workspace --all-targets -- -D warnings 2>&1 | tail -3`（预期无告警）→ `set -o pipefail; cargo test --release -p only-js db_import 2>&1 | tail -3`（预期 45 passed）。
- [ ] **Step 6: 记录**：设计稿「实现记录 ①」填实际模块清单、use 前缀改动逐条、相位函数名。

### Task 2: ② 拆 `plugins/oj-blob-s3/src/lib.rs`

**Files:**
- Modify: `plugins/oj-blob-s3/src/lib.rs`（保留入口/VTABLE/descriptor/init/state/S3Cfg/build_store/runtime）
- Create: `plugins/oj-blob-s3/src/ops_object.rs`（← impl 块 L98-485）、`plugins/oj-blob-s3/src/ops_admin.rs`（← impl 块 L663-1058 + `version_rows`/`parse_http_date_ms`/`upload_url_envelope`）
- Test: 现三个 inline `#[cfg(test)]` 块（含 5 条 `real_*`）外移为 `ops_object_tests.rs` / `ops_admin_tests.rs` / 保留 lib 侧小用例；正文不改，仅 `#[path]` 接线。

**Interfaces:**
- Produces: `BlobPluginState` 的方法集合不变（两个 impl 块分散到子文件，Rust 合法）；`OJ_TEST_S3` DSN 格式 `endpoint|bucket|region|access|secret|path_style` 不变。

- [ ] **Step 1: MinIO 基线**：`container start poc-minio` → `container list` 取 IP → 拼最新 DSN（凭据 `minioadmin/minioadmin`）→ `OJ_TEST_S3=<dsn> set -o pipefail; cargo test --release -p oj-blob-s3 real_ 2>&1 | tail -3` → 记录 real 腿通过条数（预期 5 条）；再跑本地腿 `cargo test --release -p oj-blob-s3` 记条数。跑完 `container stop poc-minio`。
- [ ] **Step 2: 拆 impl 块**：两块 `impl BlobPluginState` 按行号整块迁入 ops_object.rs / ops_admin.rs（`impl` 跨文件同 crate 合法）；自由函数按归属随迁；`lib.rs` 顶部 `mod ops_object; mod ops_admin;`。
- [ ] **Step 3: 测试外移**：inline 测试块按其 subject 外移，`#[path]` 指回同级文件；`use` 前缀断裂只改前缀行并登记。
- [ ] **Step 4: 门禁（本地）**：fmt → clippy workspace → `cargo test --release -p oj-blob-s3`（条数与 Step 1 一致）。
- [ ] **Step 5: 门禁（MinIO 复跑）**：重启 poc-minio，重跑 `real_` 腿，条数与 Step 1 对账；停容器。
- [ ] **Step 6: 记录**：实现记录 ②（模块清单、DSN 实际值不记入文档——凭据纪律，只记「同 memory」）。

### Task 3: ③ 拆 `src/bridge/query.rs`

**Files:**
- Modify: `src/bridge/query.rs`（瘦身为 `query` 模块根：re-export + 共享小工具）
- Create: `src/bridge/query/{types,cond,guard,tenant,select,verb}.rs`（分桶见设计稿 §每文件拆分设计③）
- Test: `src/bridge/query_tests.rs` 声明随模块根保留，正文不改。

**Interfaces:**
- Consumes: 现有 `pub(crate) fn to_qv/escape_like/build_sql/value_to_json/lookup` 与 `op_db_query_build/op_db_query_sql` 的全部外部调用点。
- Produces: `query::` 下同名路径经 `pub use` 全部维持；`mod.rs` L90 `mod query;` 声明不动。

- [ ] **Step 1: 基线**：`set -o pipefail; cargo test --release -p only-js query 2>&1 | grep 'test result' | head -2` → 记条数。
- [ ] **Step 2: 建目录分桶**：六个子文件按设计稿行号锚点迁入（types=类型+serde；cond=条件表达式族；guard=registry/guard_*/reject_nested_*/normalize_limit/validate_truncate/validate_verb；tenant=apply_tenant 族；select=build_select_stmt+build_with_clause；verb=build_statement/Exec/exec_route/op_db_query_build/op_db_query_sql/参数工具）。
- [ ] **Step 3: `build_select_stmt`（~340 行）与 `op_db_query_build`（~310 行）拆相位**：按 clause / 按 verb 分派拆私有函数，顺序与行为零改动；删除相关 `#[allow]`（若有）。
- [ ] **Step 4: 模块根 re-export**：`query.rs` 变 `query/mod.rs` 形态（或保 `query.rs`+目录，二者取一，采用 Rust 2018 合法形式），`pub(crate)`/`pub` 项经 `pub use` 维持原可见性。
- [ ] **Step 5: 门禁**：fmt → clippy workspace → `-p only-js query` 条数对账。
- [ ] **Step 6: 记录**：实现记录 ③。

### Task 4: ④ 拆 `oj/src/app.rs`

**Files:**
- Modify: `oj/src/app.rs`（瘦身为 App/ClientTransport 壳 + re-export）
- Create: `oj/src/app/{assemble,worker_init,legacy_view,gates,mounts}.rs`（分桶见设计稿 §④，含两个巨型函数拆相位）
- Test: `oj/src/app_tests.rs`、`oj/src/app_assembly_tests.rs` 声明留在 app.rs（`#[path]` 不变），正文不改。

**Interfaces:**
- Produces: `App::from_config` / `from_config_as_worker` 签名不变（9/10 参原样，收参 struct 是否引入由实现裁量——若引入则仅作内部相位函数形参，public 签名不动）；`pub use` 维持 `app::` 外部路径。

- [ ] **Step 1: 基线**：`set -o pipefail; cargo test --release -p oj app 2>&1 | grep 'test result' | head -3` → 记条数。
- [ ] **Step 2: 散装 helper 分桶**：legacy_view/gates/mounts 三桶按设计稿函数清单迁出（纯移动）。
- [ ] **Step 3: `assemble_backend`（~800 行）拆装配相位**：按阶段（kv/mq → schema+modules → jwt/oidc/sso → mail/ldap → runtime mounts → cert → 静态选项）提私有函数，`app/assemble.rs` 承载；`#[allow(clippy::too_many_arguments)]` 复核。
- [ ] **Step 4: `from_config_as_worker`（~830 行）拆初始化相位**：按既有「23 步」注释分组提相位函数至 `app/worker_init.rs`；删除 L2129 `#[allow(clippy::too_many_lines)]`（全仓库唯一压制点，验收项）。
- [ ] **Step 5: 门禁**：fmt → clippy workspace → `-p oj app` 条数对账。
- [ ] **Step 6: 记录**：实现记录 ④。

### Task 5: ⑤ 拆 `src/bridge/mod.rs`（最后，最热）

**Files:**
- Modify: `src/bridge/mod.rs`（保留模块声明/bridge_ext/BRIDGE_ESM/op_finish/op_driver_error/Bridge 结构体与构造/Capture）
- Create: `src/bridge/state.rs`（StableState/Extras/ReqState+impl/ModuleCtx/PerGenAssembly）、`src/bridge/run_chain.rs`（impl Bridge 运行链路，L1175-2204 分函数）、`src/bridge/sessions.rs`（TaskSession/WsSession/WsOutcome/RunError/start_inspector/driver_script）
- Test: `src/bridge/mod_tests.rs` 等 5 个测试文件声明不动，正文不改。

**Interfaces:**
- Produces: `bridge::StableState/ReqState/Extras/Bridge::*` 全部路径经 mod.rs re-export 维持；`oj_plugin_entry!`/插件装配层（serve_cmd）调用点不受影响。

- [ ] **Step 1: 基线**：`set -o pipefail; cargo test --release -p only-js 2>&1 | grep 'test result' | head -2` → 记条数（mod_tests 全量即此 crate 全量）。
- [ ] **Step 2: 拆 state.rs**：三大状态结构 + impl 整块迁出（纯移动）；mod.rs `mod state; pub use state::*;` 或逐项 re-export（取编译最小 diff）。
- [ ] **Step 3: 拆 run_chain.rs**：`impl Bridge` L1175-2204 按 checkout→重置→执行→捕获分段提私有函数（跨文件 impl 块）；**严禁**触碰运行时注入时序（命名注册表须在首次 run 前）。
- [ ] **Step 4: 拆 sessions.rs**：会话/inspector 项迁出。
- [ ] **Step 5: 门禁**：fmt → clippy workspace → `-p only-js` 全量条数对账 → `set -o pipefail; cargo test --release -p oj 2>&1 | grep 'test result' | head -3`（e2e 抽验，含 supervisor/worker 形态默认路径）。
- [ ] **Step 6: 记录**：实现记录 ⑤。

### Task 6: 收尾（workspace 全量 + 验收清单 + 汇报提交）

- [ ] **Step 1: workspace 三门禁**：`cargo fmt --check`；`cargo clippy --release --workspace --all-targets -- -D warnings`；`set -o pipefail; cargo test --release --workspace 2>&1 | grep -E 'test result' | sort | uniq -c`（env-gated 腿诚实 skip 属预期；条数与各任务基线汇总对账）。
- [ ] **Step 2: `too_many_lines` 验收**：`grep -rn 'too_many_lines' src/ oj/src/ serve/src/ plugins/*/src/` → 仅允许出现在本轮未触碰文件。
- [ ] **Step 3: pub 路径核对**：`grep -rn 'query::' src/ serve/src/ oj/src/ --include='*.rs' | grep -v bridge/query` 与 `db_import::` 同法抽查外部调用点编译即证（clippy workspace 已覆盖，此步为登记）。
- [ ] **Step 4: 验收清单过账**：设计稿 §验收清单逐项勾选；实现记录五段落齐。
- [ ] **Step 5: 汇报并等待提交决定**：向用户汇报各文件前后行数与条数对账表；用户批准后一次性提交（分支 `refactor/megafile-split-1`，尾行裸行 `unix@vip.qq.com ai`，spec+plan+实现同批）。
