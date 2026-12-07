# v0.1.152：helper 暴露接线 + sheet 轴框架侧 实施计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 交付 v0.1.152 两件框架侧遗留：①P2 台账 P3 接线项——readChunks/writeChunks helper 经 blob global 暴露给 handler/worker（五处披露回改）；②P1.5 框架侧——`sheet` 轴（oj-plugin-ffi SheetVtable 提案形态 + TYPED_AXES + 装配槽 + `sheet.*` 抛错桩 + generic 同名 fail-fast）。

**Architecture:** helper 暴露走 lazy 代理先例（bootstrap `ojSqlLoad` 同款：`core.createLazyLoader` + 箭头转发，handler/worker 全 runtime 可达，零静态冷启动成本）；sheet 轴按 spec §5.8 冻结约束落为**具体提案**——`SheetVtable { caps: u64, call }` 二进制安全 RPC 面（RVec<u8> 进出，拒绝 JSON-string 通道），**op 词表与载荷编码待 oj-office 追认**（caps 协商字保证后续演进修不 bump ABI）；插件缺位时 `sheet.*` 恒抛错桩，分发管道随追认任务落地。

**Tech Stack:** deno_core 0.411、oj-plugin-ffi（stabby RResult/RVec/FfiFuture）、libloading dlsym。

**Spec:** `docs/superpowers/specs/2026-12-06-engine-inruntime-design.md` §5.8（sheet 契约）、§5.6（helper）、§7.1（devkit）。

## Global Constraints

- 版本 bump **v0.1.152**（oj/Cargo.toml + Cargo.lock + CHANGELOG 新节）。
- 加轴零破坏（CLAUDE.md）：旧插件缺 `oj_plugin_axis_sheet` 符号即跳过；**加轴四处同步**——`plugin_loader::TYPED_AXES` / `fill_typed_slot` / `Registrations::provides` / oj-plugin-ffi 新 vtable 类型（provides() 返回 Option 的兜底注释点名的漏改回归，测试钉）。
- 保留名语义（spec §5.8）：`sheet` 自本版起为保留名——generic 声明名为 sheet → 装配期 fail-fast（先例 serve_cmd.rs:1900 predict/mgmt 冲突检查）。
- `sheet.*` 抛错桩文案冻结：`sheet axis not provided (plugin oj-xlsx-sheet missing or not enabled)`——进 api-manual 错误表。
- SheetVtable 提案形态（spec §5.8 约束）：`caps: u64` + `call: extern "C" fn(op: RString, args: RVec<u8>) -> FfiFuture`——二进制安全（无 JSON-string/base64 载荷通道）、async 同形、错误 RResult 透传；**不改 ABI_VERSION**（加轴零破坏）；docs 标注「op 词表待 oj-office 追认」。
- helper 暴露后回改五处披露（P2 台账：api-manual §6 注释 / SKILL 陷阱行 / 场景 89 / README / CHANGELOG v0.1.151——改为「blob.readChunks/writeChunks 已可达」）。
- bootstrap.js 7-bit ASCII；lazy ESM 编译期 ASCII；测试 --release；deadline 轮询；尾行裸行 `unix@vip.qq.com ai`；git add 只列本任务文件。

## Review Focus

1. **四处加轴同步漏改**——期望：provides() 对 sheet 轴返回 Some（兜底注释点名的漏改回归，测试钉 sheet 在 TYPED_AXES 且 provides 非 None）。→ T2 测试。
2. **generic 声明撞保留名**——期望：清单 generic(sheet) → 装配期 fail-fast 而非静默进泛型注册表。→ T2 测试 `generic_sheet_declaration_fails_fast`。
3. **lazy 代理的同步装载语义**——期望：`blob.readChunks(...)` 首调经 createLazyLoader 同步装载模块再调（返回 Promise），池化 runtime 冷启动零成本（不静态进 bootstrap ESM 图）。→ T2 测试直调腿。
4. **SheetVtable 的 ABI 稳定性**——期望：caps 字段在结构首槽； stabby 可转译（RVec<u8>/RString/FfiFuture 全既有件）；**不改 ABI_VERSION**（既有插件零重编译）。→ T2 测试 + Cargo.lock 无 stabby 版本漂移核查。
5. **披露回改完整性**——期望：五处 P2 披露全部回改为可用态（grep 无「仅探针可达」残留），场景 89 换 helper 直用形态。→ T3 核查。

---

### Task 1: 版本 bump + helper 暴露接线

**Files:**
- Modify: `oj/Cargo.toml`（0.1.152）+ `Cargo.lock` + `CHANGELOG.md`（新节 v0.1.152（未发布））
- Modify: `src/bridge/bootstrap.js`（blob global 追加两方法，ojSqlLoad lazy 代理先例 :2075-2082 形态：`const ojBlobChunksLoad = core.createLazyLoader("ext:bridge_ext/blob_chunks_impl.js")` + `readChunks: (key, opts) => ojBlobChunksLoad().readChunks(key, opts)` / `writeChunks: (key, chunks, opts) => ojBlobChunksLoad().writeChunks(key, chunks, opts)`——紧邻 putStream 族，ASCII）
- Modify: `docs/devkit/api-manual.md` + `docs/devkit/SKILL.md` + `docs/devkit/scenarios.md` + `docs/devkit/README.md`（五处披露回改：blob.readChunks/writeChunks 已可达（blob global 方法，handler/worker 通用），场景 89 改 helper 直用形态）
- Test: `src/bridge/node_compat_tests.rs`（或 blob_tests 邻位）lazy 通道直调腿

**Interfaces:**
- Produces: `blob.readChunks(key, opts?)` / `blob.writeChunks(key, chunks, opts?)`（blob global 方法，handler/worker 通用，async）。
- [ ] **Step 1: 失败测试**：`blob_read_chunks_reachable_from_handler`（装配 runtime 内 `blob.writeChunks` + `for await blob.readChunks` 往返——照 T2(P2) lazy 探针腿形态但走 blob global 而非 createLazyLoader 直拉）；`blob_chunks_methods_lazy_not_static`（bootstrap ESM 静态图无 blob_chunks_impl——grep 断言或 mod_tests 既有护栏延伸）。**Step 2: 确认失败**。**Step 3: 实现**（bootstrap 代理 + devkit 五处回改 + CHANGELOG）。**Step 4: 全量 `-p only-js` + fmt/clippy + xtask 契约**。**Step 5: Commit** `feat(blob): readChunks/writeChunks 暴露 blob global——handler/worker 可达（v0.1.152 P3 接线项）`（bump + CHANGELOG + devkit 同 commit）。

### Task 2: sheet 轴框架侧（SheetVtable 提案 + 装配 + 抛错桩）

**Files:**
- Modify: `oj-plugin-ffi/src/lib.rs`（`pub struct SheetVtable { pub caps: u64, pub call: extern "C" fn(op: RString, args: RVec<u8>) -> FfiFuture }` + pub use + 提案文档注释：op 词表待 oj-office 追认、caps bit0 = 基础 open/inspect/apply 语义占位）
- Modify: `src/bridge/plugin_loader.rs`（TYPED_AXES += "sheet"；fill_typed_slot/Registrations/provides 四处同步——**含 Registrations 新增 sheet 槽字段**）
- Modify: `src/bridge/mod.rs`（StableState/Extras 增 sheet 槽装配；装配层 generic 声明名 sheet → fail-fast，文案逐字 `[oj-plugin] '{plugin}': axis 'sheet' is reserved for the typed sheet axis (generic declaration not allowed)`）
- Modify: `src/bridge/bootstrap.js`（`globalThis.sheet` 抛错桩：每次属性访问/调用抛冻结文案——getter 形态或直接 throw 函数，ASCII）
- Modify: `oj/src/serve_cmd.rs`（装配层冲突检查挂点——照 predict/mgmt 先例 :1900 形态，报告写明实际落点）
- Test: `src/bridge/plugin_loader` 测试（或 mod_tests）+ `src/bridge/mod_tests.rs` 邻位 + mini 插件 fixture（tests/plugins/mini* 家族形态：新建 `mini-sheet` 演练夹具——若夹具家族构建成本高则降为单元级分类测试，报告写明）

**Interfaces:**
- Produces: `oj_plugin_ffi::SheetVtable`（提案形态，冻结注释）；TYPED_AXES 十轴；`sheet.*` 抛错桩（分发管道待追认任务）；装配 fail-fast 语义。
- [ ] **Step 1: 失败测试**：`sheet_axis_in_typed_axes_and_provides`（TYPED_AXES 含 sheet + provides("sheet")==Some——四处同步漏改回归钉）；`generic_sheet_declaration_fails_fast`（清单 generic(sheet) → Err/拒绝含冻结文案）；`sheet_global_throws_frozen_copy`（no-plugin runtime 里 `sheet.open` / `sheet()` 抛逐字 `sheet axis not provided (plugin oj-xlsx-sheet missing or not enabled)`）；`sheet_vtable_abi_stable_shape`（SheetVtable 首槽 caps + stabby 可转译——编译期 + Cargo.lock 无 stabby 漂移断言）。**Step 2: 确认失败**。**Step 3: 实现**。**Step 4: 全量 `-p only-js` + `-p oj`（插件家族测试）+ fmt/clippy**。**Step 5: Commit** `feat(sheet): sheet 轴框架侧——SheetVtable 提案/装配槽/抛错桩/保留名 fail-fast（P1.5，v0.1.152）`。

### Task 3: devkit + CHANGELOG + 收口门禁

**Files:**
- Modify: `docs/devkit/api-manual.md`（sheet.* 节：抛错桩形态 + SheetVtable 提案状态（待 oj-office 追认）+ 保留名 fail-fast 行进错误表；§13 补两文案行）
- Modify: `docs/devkit/SKILL.md`（陷阱：sheet 保留名 generic 声明会 fail-fast；SheetVtable op 词表未冻结前勿写消费代码）
- Modify: `docs/devkit/README.md`（v0.1.152 条目）
- Modify: `CHANGELOG.md`（v0.1.152 段终稿）
- [ ] **Step 1**: 三件对齐（api-manual/SKILL/README；scenarios 无新增场景）。**Step 2**: `cargo xtask build` + `cargo test --release -p xtask` 绿。**Step 3**: `cargo fmt --check` + `cargo clippy --release --workspace --all-targets -- -D warnings` + `cargo test --release --workspace`（set -o pipefail）+ 冒烟六探针 exit 0（本版无新探针——回归确认）。**Step 4: Commit** `docs(devkit)+chore(v0.1.152): 收口——helper 可达披露回改/sheet 轴提案态`。
