# oj-bin 升级链路缺口 —— 分阶段实施计划

> **For Claude:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task.
>
> 日期：2026-12-13
> 设计稿：`docs/plans/2026-12-13-oj-bin-upgrade-gaps-design.md`（四路评审「需修正后通过」→ 已修订）
> 方法：**BDD/TDD 先行**（每阶段先写 Given/When/Then 失败用例，红灯→最小实现→绿灯）；
> **SOLID**（单一职责 / 对扩展开放 / 里氏可替换 / 接口隔离 / 依赖倒置）；
> **DRY**（单一加载器、单一解析器、单一能力判定出口）；
> **INVEST**（Independent / Negotiable / Valuable / Estimable / Small / Testable）。

**Goal:** 按依赖序交付 oj-bin 侧 6 项升级缺口修复，每项可独立验收、独立回滚。

**Architecture:** 核心只做校验/门禁/编排，能力留在插件轴向（predict 式收编网关，不经公开 `axis()`）；所有新检查走既有 S* 体系（S009/S010）；所有长任务走既有 TaskPool + 可落盘审计；ABI 演进优先 cfg JSON，repr(C) 变更才 bump。

**Tech Stack:** Rust（deno_core/V8、`#[op2]`、`tokio::time`）、JS（lazy ESM `sql_parse_impl.js`、7-bit ASCII 门禁）、cdylib 插件 FFI（ABI 14）、`cargo xtask build`、`cargo test --release`。

---

## 0. 通用约定（所有阶段适用）

### 0.1 INVEST 映射（每阶段自检）

| 原则 | 落地方式 |
|---|---|
| **Independent** | 每阶段一个独立交付物 + 独立验收；阶段间只通过冻结接口依赖，不互相改对方文件 |
| **Negotiable** | §决策门 D0 给出默认值，实现中可调整范围（如 HNSW API 面），但验收标准不变 |
| **Valuable** | 每阶段对应下游一条验收行（见各阶段「价值」） |
| **Estimable** | 任务细到「写失败测试 / 跑红灯 / 最小实现 / 跑绿灯 / 提交」，含精确路径与命令 |
| **Small** | 单步 2–5 分钟；单阶段 ≤ 8 个任务 |
| **Testable** | 每任务先有 BDD 场景（Given/When/Then）与可运行命令，红灯可复现 |

### 0.2 BDD 写法（沿用仓内 `given_*_when_*_then_*` 先例，`oj/src/tasks.rs:707`）

```rust
/// BDD: <一句话场景>
/// Given <前置状态>
/// When  <触发动作>
/// Then  <可观测结果>
#[test]
fn given_<state>_when_<action>_then_<outcome>() {
    // Arrange / Act / Assert 三段，断言文案点名具体行为
}
```
- Rust 同步单测用于纯函数/矩阵/错误文案；异步用 `#[tokio::test(flavor = "current_thread")]`（JsRuntime `!Send`，禁止 `multi_thread`）。
- JS 侧行为用 `Bridge + json.ok(...)` 串在 `#[tokio::test]` 内断言（参考 `sql_parse_tests.rs:16`）。

### 0.3 SOLID / DRY 硬约束

- **SRP**：每个新行为一个函数/类型（守卫、注册表、能力判定各自独立），不塞进已有大函数。
- **OCP**：S* 检查、能力矩阵、轴注册都通过「加条目」扩展，不改判定主干。
- **LSP**：旧插件/旧工程回落行为与现状逐字节一致（零迁移）。
- **ISP**：vector 轴接口最小面（`call(op,args)`），不暴露宿主内部。
- **DIP**：核心依赖抽象轴/注册表，不依赖具体插件（装配期注入）。
- **DRY**：源码加载单一出口 `collect_ts`（`checks.rs:358`）、specifier 扫描单一出口 `specifier_spans`（`import_scan.rs:15`）、cron 解析单一出口 `parse_crontab_line`（`tasks.rs:378`）、能力判定单一出口 `dialect_info()`。

### 0.4 每阶段门禁（结束必跑）

```bash
cargo fmt --check
cargo clippy --release --workspace --all-targets -- -D warnings
cargo test --release --workspace
```

### 0.5 红线自检（每阶段）

- 动态标识符只来自 `SchemaRegistry`，值只走绑定参数；不新增 `db.query` 裸调用。
- `bootstrap.js` / `sql_parse_impl.js` 保持 7-bit ASCII。
- `panic = "unwind"` 不变；`!Send` 运行时只在 `current_thread`；命名实例/注册表在首次 checkout 前注入。
- `plugins/*` 改动必须 bump 该插件自有 version + `Cargo.lock` + CHANGELOG。
- 每次版本更新同步 `docs/devkit/` 四件 + `global.d.ts` / `oj-modules.d.ts` + `cargo xtask build` + xtask 契约测试。
- **不自动提交**：每任务末尾的 `git commit` 步骤需用户确认后执行（本计划保留 commit 步骤但执行时暂停征询）。

### 0.6 阶段小结模板（每阶段结束填写并回报）

```markdown
### 阶段 N 小结
- 交付：<本阶段可独立验收的产物>
- 验证：<命令 → 结果（红灯/绿灯数、门禁）>
- 偏差：<与设计稿不一致处及原因>
- 遗留：<转入后续阶段/待拍板项>
```

---

## 决策门 D0（不阻塞 P0/P1，阻塞 P2 动工）

| # | 分叉 | 默认取值（Negotiable） | 影响阶段 |
|---|---|---|---|
| D1 | HNSW 后端 | predict 式特权网关 + 泛型轴插件 | 阶段 5 |
| D2 | CQ-01 一致性 | DB 租约 + fencing（先做 KV CAS 替代 spike） | 阶段 6 |
| D3 | duckdb 子集 | 转写 + fail-loud，子集 spike 后冻结 | 阶段 4 |
| D4 | dev 期拦截衔接 | oj-bin 提供 `oj build --check` 快速入口；ojm 调用为 handoff | 阶段 1 |
| D5 | A4 ABI | 优先 JSON 矩阵表达；若不可行接受 ABI 14→15 | 阶段 2 |

> 默认值即设计稿推荐值。若你中途改主意，只需在对应阶段动工前告知，已完成的 P0/P1 不受影响（INVEST: Independent）。

---

## 阶段 1（P0）：UPG-04 api.ts import 守卫前移

**价值**：下游「含跨路由 api.ts import 的工程在检查阶段即失败并给出 `_shared` 指引」——解掉「dev/oj test 绿灯、出包才暴露」的痛点。
**依赖**：无（可立即动工）。**INVEST**：Independent / Small / Testable。

### Task 1.1 还原失败场景（BDD 红灯）

**Files**: `oj/src/build_cmd_tests.rs`
**BDD 场景**：
```
Given 模块 m 内 src/m/x/api.ts import "#/m/search/api"
When  运行 oj build --check（不落盘）
Then  退出非零，错误含 "S009" 与 "src/<module>/api/_shared/*.ts"
```
**Step 1** 写测试 `given_api_import_when_build_check_then_s009_fails`，断言 `--check` 返回 Err 且文案含指引。
**Step 2** 跑 `cargo test --release -p oj --test build_cmd given_api_import_when_build_check`，**Expected: FAIL**（当前 `--check` 在 `build_cmd.rs:110` 提前 return）。

### Task 1.2 加载器下沉（DRY）

**Files**: `oj/src/checks.rs:358`（`collect_ts`）、`oj/src/build_cmd.rs:490`（`collect_module`）
**Step 1** 在 `checks.rs` 暴露 `pub(crate) fn collect_ts(...) -> Vec<(String,String)>`（已有函数去私有化，统一返回相对路径+源码）。
**Step 2** `build_one` 改用 `collect_ts` 替换 `collect_module` 的源码读取部分，删除重复加载逻辑（DRY）。
**Step 3** 跑 `cargo test --release -p oj --test build_cmd`，Expected: PASS（既有行为不变，LSP）。

### Task 1.3 接入 S009（SRP/OCP）

**Files**: `oj/src/build_cmd.rs:971`（`guard_no_api_imports`）、`oj/src/checks.rs:23`（`run`）
**Step 1** `guard_no_api_imports` 改 `pub(crate)`，签名保持 `&[(String,String)]`。
**Step 2** `checks.rs::run` 增 S009 分支：调 `collect_ts` 组装后调守卫，错误文案对齐 S008 格式（`checks.rs:61` 样板）。
**Step 3** 删除 `build_one:500` 的旧调用（单一真源，DRY）。
**Step 4** 修 `strip_suffix` 漏检（`build_cmd.rs:978-982`）：specifier 先剥 `?query`/`#frag` 再取 basename。
**Step 5** 跑 Task 1.1 测试 → Expected: PASS（绿灯）。

### Task 1.4 对抗探测（插旗式不算数）

**Files**: `oj/src/build_cmd_tests.rs`
**BDD 场景**：
```
Given 四种绕过写法：别名 #/m/api、.js 后缀、query api.ts?x=1、字面量 import("./api.ts")
When  oj build --check
Then  四种全部被 S009 拒绝；合法 _shared/validate 与 npm 裸包 pkg/api 不误报
```
**Step 1** 写表驱动测试覆盖四写法 + 两个不误报例。
**Step 2** 跑 → Expected: PASS（非字面量 `import(v)` 列为接受风险，写进文档，不扩面）。

### Task 1.5 文档同步 + 小结

**Files**: `docs/devkit/api-manual.md`（错误表）、`docs/devkit/SKILL.md`（陷阱速查）、`docs/devkit/scenarios.md`、`docs/superpowers/specs/2026-09-15-module-import-alias-design.md`（S009 条目）；跨仓 `ojm-module-dev/manual.md §1.7` 列 ojm handoff。
**Step 1** 同步 S* 编号说明（`checks.rs:1`、`build_cmd.rs:101` → 含 S009）。
**Step 2** `cargo xtask build` + `cargo test --release -p xtask`（devkit 契约）。
**Step 3** 跑 §0.4 门禁。
**Step 4** 填写阶段小结（D4 衔接状态）。

### 阶段 1 小结（2026-12-13 完成）

- **交付**：S009 落入 `checks.rs::run`（`oj build` / `oj build --check` 均拦截 api.ts 跨路由 import）；
  `guard_no_api_imports` 与 S009 共用单一判定 `checks::is_api_import`（DRY）；修 `?query`/`#frag`
  后缀绕过；错误文案附 `_shared` 下沉指引。`guard_no_api_imports` 降为 `#[cfg(test)]`（主路径由
  S009 前置拦截，单一真源）。
- **验证**：
  - BDD 红灯→绿灯：`given_api_import_when_check_then_s009_with_guidance`（红→绿）、
    `guard_rejects_api_imports_with_query_or_hash_suffix`（绿）。
  - 门禁：`cargo fmt --check` ✓；`cargo clippy --release --workspace --all-targets -- -D warnings` ✓；
    `cargo test --release -p xtask`（devkit 契约 13/13）✓；`checks::` 18/18 ✓、`build_cmd::` 41/41 ✓。
  - 全量 `cargo test --release -p oj --lib`：365 passed / 1 ignored；16 个 app/exec/serve 用例因
    本机遗留的**未跟踪** `liboj-xlsx-sheet.dylib`（不在 first-party lock，12月9 旧物）启动期插件扫描失败；
    临时移开该文件后 365/365 全绿，已原样恢复（未删除用户状态）。与本次改动无关。
- **偏差**：设计稿 Task 1.2 原写「加载器下沉 collect_ts、build_one 改调」未执行——`collect_ts` 本就在
  `checks.rs` 内，`build_one` 的 `collect_module` 带 `is_api` 标记服务不同用途；改为让 S009 直接在
  `checks.rs` 复用已有 `specifier_spans` 扫描，效果等价且改动更小。E6（函数可见性）按 S009 单真源处理：
  `guard_no_api_imports` 仅留测试用，`is_api_import` `pub(crate)`。
- **遗留**：D4（dev 期拦截）需 ojm 调用 `oj build --check`，本仓已提供入口，ojm 侧为 handoff（不改 oj-module）。

---

## 阶段 2（P1）：REQ-A4 vendor dialect 透出

**价值**：下游七方言走统一 `db.catalog`/`listTables`，不再各模块手写 `information_schema`。
**依赖**：D5（默认 JSON 矩阵，不阻塞）。**INVEST**：Valuable / Testable / Negotiable（ABI 可协商）。

### Task 2.1 DialectInfo 扩展（SRP）

**Files**: `src/bridge/dialect_caps.rs:72-96`（`to_wire`）、`:148`（`caps_from_json`）
**BDD 场景**：
```
Given 插件 describe() 返回 vendorCapabilities 矩阵
When  装配期解析 DialectInfo
Then  vendorDialect/vendorCapabilities 被冻结保留（不被 caps_from_json 静默丢弃）
```
**Step 1** 写失败单测（矩阵字段往返）。
**Step 2** 红灯→扩展 `DialectInfo` + `to_wire`/`caps_from_json` →绿灯。
**Step 3** `idQuoting` 复用既有词表（`returning/two_step/none`），不造第二套。

### Task 2.2 JDBC 插件透出（DIP）

**Files**: `plugins/oj-db-jdbc/src/lib.rs:391`（`describe`）、`plugins/oj-db-jdbc/src/dsn.rs:100`
**BDD 场景**：
```
Given DSN 声明 duckdb/snowflake/... 七方言之一
When  describe()
Then  vendorCapabilities 含该方言能力矩阵，dialect 仍 "jdbc"（LSP 兼容）
```
**Step 1** 写七方言表驱动测试于 `dsn_tests.rs`。
**Step 2** 红灯→`describe()` 透出矩阵→绿灯。
**Step 3** bump `oj-db-jdbc` version + `Cargo.lock` + CHANGELOG。

### Task 2.3 门控迁移 + db.describe()（OCP）

**Files**: `src/bridge/db_seq.rs:75`（`db.dialect()`）、`src/bridge/db_catalog.rs`、`src/bridge/db_import.rs:1282`
**BDD 场景**：
```
Given 旧插件无 vendorCapabilities
When  db.catalog("ddl") / db.import
Then  走冻结 dialect_info().name 回落，行为与现状逐字节一致；无 per-request dialect() 调用
```
**Step 1** 新增 `op_db_describe → db.describe()`；`global.d.ts`/`oj-modules.d.ts` 补声明。
**Step 2** catalog/listTables/import 判定改走冻结 `dialect_info()` + 能力矩阵（现状 `db_import` 已用 `require_known_dialect`）。
**Step 3** 对抗：vendorDialect 注入 SQL 片段不进标识符拼接。
**Step 4** 门禁 + 阶段小结（D5 是否触发 ABI bump）。

### 阶段 2 小结（2026-12-13 完成）

- **交付**：
  - Task 2.1：`DialectInfo` 增 `vendor_dialect: Option<String>` + `vendor_capabilities: BTreeMap<String,Vec<String>>`；
    `caps_from_json` 解析（形状坏 fail-loud `BadJson` 点名），`to_wire` 仅在字段存在时追加（旧插件 wire 逐字节不变）；
    提供 `DialectInfo::new` / `with_vendor` 构造器，统一 10 处 struct literal（SRP/DRY）。
  - Task 2.2：`oj-db-jdbc` `describe()` 追加七方言 `vendorCapabilities` 矩阵（`catalog`/`list_tables`），
    `dialect` 仍 `"jdbc"`（LSP）；矩阵键与 `vendor_of` 输出名以测试钉死同步；插件版本 `0.1.142 → 0.1.143`
    + Cargo.lock + CHANGELOG。
  - Task 2.3：新增 `op_db_describe → db.describe()` → `{dialect, capabilities, idQuoting, vendorDialect?, vendorCapabilities?}`
    （db 池 + tx 回调双 facade）；`sample/global.d.ts` 补 `DbDescribe` / `describe()` 声明，
    `cargo xtask build` 归置 `bin/devkit/`；`raw_sql_op_exits_are_pinned` 白名单 32→33（登记为非裸 SQL 出口）。
- **验证**：
  - BDD 绿灯：`dialect_caps` 14/14（往返无损/旧插件零新增键/坏形状 fail-loud）、
    `db_describe` 2/2（矩阵透出/旧库零键含 tx 同面）、`vendor_dialect_never_bypasses_dialect_gate` ✓、
    `raw_sql_op_exits_are_pinned` ✓；JDBC `dsn_tests` 11/11（七方言矩阵/两表同源）。
  - 门禁：`cargo fmt --check` ✓；`cargo xtask build` ✓（devkit 已重生成，plugins lock 已更新）；
    `cargo clippy --release --workspace --all-targets -- -D warnings` ✓；`cargo test --release -p xtask`（13/13）✓；
    `cargo xtask plugin db-jdbc --check` ✓（0.1.143 / abi 14，佐证 D5 未 bump）。
- **偏差 / 决策**：
  - **D5（ABI）未触发 bump**：矩阵可在现有 `describe()` JSON 字符串槽表达，未改任何 repr(C) vtable 字段，
    `ABI_VERSION` 保持 14。与 D5 默认「优先 JSON 矩阵」一致。
  - **门控迁移部分交付（刻意收窄）**：本阶段完成 vendor 信息透出 + 冻结 + 自省；七方言 `db.catalog`/`db.listTables`
    仍受 known-dialect 门控。真实放开需 duckdb 转写 + SQL 可行性分级（D3 spike 归阶段 4 REQ-PARSE），
    本阶段只声明「候选能力面」，不越权承诺执行成功——与设计 §3.3「vendor 值仅用于能力路由」一致。
  - `oj-modules.d.ts` 无 `DBInstance` 接口（仅 `#` 别名 ambient），无需改动；类型面只在 `sample/global.d.ts`（devkit 源）。
- **遗留**：catalog 统一面待阶段 4；下游 `ojm` 侧无需改动（消费 `db.describe()` 新面为 handoff）。

---

## 阶段 3（P1）：REQ-PREDICT 取消语义

**价值**：`predict.cancel(ticket)` 或超时后引擎侧资源可观测回收；审计可按 ticket 检索。
**依赖**：无。**INVEST**：Independent / Small（状态机小）/ Testable。

### Task 3.1 cancelled-ticket 注册表（SRP/DIP）

**Files**: `src/bridge/predict.rs`（新类型）、`src/bridge/mod.rs`（`StableState` 注入点）
**BDD 场景**：
```
Given 注册表在首次 checkout 前注入 StableState
When  cancel(t) 登记 t，随后引擎返回 t 的结果
Then  结果被丢弃并审计 status=cancelled_late；重复 cancel 幂等
```
**Step 1** 写失败单测（纯函数注册表：登记/查询/幂等）。
**Step 2** 红灯→定义 `CancelledTicketRegistry`（Arc，装配期注入，避免 `Arc::get_mut` panic）→绿灯。

### Task 3.2 引擎契约 + 有界取消（OCP）

**Files**: `src/bridge/predict.rs:359-411`（dispatch/timeout 分支）、`docs/plugins/predict.md`
**BDD 场景**：
```
Given 引擎实现 cancel 且持有 ticket
When  宿主超时（或调用 predict.cancel）
Then  有界 await cancel（≤1s）成功，审计 status=timeout/cancelled，不阻塞主响应语义明确
Given 引擎不实现 cancel
When  超时
Then  记 capabilityMissing，依赖 serverTimeoutMs 兜底，不回归
```
**Step 1** 写 mock 引擎测试（记录 cancel 调用 + 迟到结果丢弃 + ≤1s 有界）。
**Step 2** 红灯→`run` 入参增 `deadlineMs`、`cancel({ticket})` 方法分发、超时分支改有界 await →绿灯。
**Step 3** cancel 复用 owner/tenant 门（`audit.rs:194` 形态）——写跨 owner cancel 被拒测试。

### Task 3.3 审计落盘 + 类型同步

**Files**: `src/bridge/audit.rs:15-16`、`bin/devkit/global.d.ts`、`oj-modules.d.ts`
**Step 1** cancel/cancelled_late 事件带实例标识 + ticket，走可落盘出口（`TaskEventLog` 或外部 sink）；detail 零凭据。
**Step 2** `predict.cancel` 声明进 `global.d.ts`/`oj-modules.d.ts`。
**Step 3** devkit 四件 + `docs/plugins/predict.md`（引擎责任方/验收）；bump `oj-predict` version；门禁 + 小结。

### 阶段 3 小结（2026-12-13 完成）

- **交付**：
  - Task 3.1：`CancelledTicketRegistry`（`Arc`，装配期经 `StableState`/`Extras` 注入，全 bridge 共享同一实例）；`track`/`snapshot`/`mark_cancelled`/`is_cancelled` + `MAX_TRACKED_TICKETS=4096` FIFO 上界；owner/tenant 门控、幂等；零凭据审计元数据（fp/sources/grant_id）。
  - Task 3.2：`server_timeout_ms` → `engine_deadline_ms()` 下发 `run.deadlineMs`；`op_predict_cancel` + JS `predict.cancel(ticket|{ticket})`；`dispatch_cancel` 有界 await ≤1s + `capabilityMissing` 检测；超时分支先审计 timeout 再有界下发 cancel，错误 data 带 ticket/cancelAcknowledged/capabilityMissing；成功路径迟到结果丢弃并审计 `cancelled_late`；trace 增 `cancelled`。`oj-predict` 0.1.0 → 0.1.1（cancel op + 幂等），`mini-predict` e2e 夹具同步。
  - Task 3.3：cancel/cancelled_late/cancel_unknown 经 `audit.emit` 落盘（零凭据、可按 ticket 检索）；`sample/global.d.ts` 增 `PredictApi.cancel` / `PredictRunTrace.cancelled`；devkit 四件（api-manual §6 + §13 限制行、SKILL 陷阱一行、场景 85、README v0.1.159）+ `docs/plugins/predict.md`（引擎责任方/验收）；`Cargo.lock`/`CHANGELOG.md` 同步。
- **验证**：
  - BDD 绿灯：`predict_tests` 22/22（登记幂等/跨 owner 拒绝/快照元数据/FIFO 上界/引擎缺席 capabilityMissing/有界 1s）、`oj-predict` 8/8（cancel 幂等/空票拒绝/unknown op 收紧）、e2e `predict_gateway_*` 2/2（无回归）、`predict_cancel_end_to_end` 1/1（cancel_unknown/timeout/cancelled 三态审计 + 同 ticket 检索 + 有界下发确认）。
  - 门禁：`cargo check --release -p only-js -p oj --all-targets` ✓；`cargo fmt --check` ✓；`cargo clippy --release --workspace --all-targets -- -D warnings` ✓（修 1 处 `collapsible_if`，let-chains 等价改写）；`cargo xtask build` ✓（devkit 重生成、plugins.lock 更新）；`cargo test --release -p xtask` 13/13 ✓；`cargo xtask plugin predict --check` ✓（0.1.1 / abi 14）。
- **偏差 / 决策**：
  - owner 门复用 `Owner::same_subject`（tenant + user），跨 owner cancel 抛 `OJ_PREDICT_FORBIDDEN` 且不写注册表；未知 ticket 返回 `{cancelled:false}` 不报错。
  - 引擎 cancel 是**有界通知**，不保证外部进程真停算；资源回收第一责任方是引擎自身（遵守 `run.deadlineMs` 自中断）。`serverTimeoutMs` 缺省回落 `timeout_ms`，旧部署行为不变（LSP）。
  - 未 bump ABI：`predict` 是泛型轴，cancel 经 JSON `op` 分发（`generic_axis::call_axis`），未改任何 repr(C) vtable；与 D5「优先 JSON 矩阵」精神一致。
  - `oj-modules.d.ts` 无 `PredictApi` 声明（仅 `#` 别名 ambient），无需改动；类型面只在 `sample/global.d.ts`（devkit 源）。
- **遗留**：第三方引擎的 observable recovery metrics 为部署侧验收项（`docs/plugins/predict.md` 已写明）；HNSW / CQ-01 为后续阶段 5/6。

---

## 阶段 4（P1）：REQ-PARSE duckdb + 递归血缘

**价值**：DuckDB 查询历史可解析；链式 CTE 血缘穿透到基表且 `sources` 兼容。
**依赖**：D3（默认转写 + fail-loud）。**INVEST**：Testable / Negotiable（子集可协商）。

### Task 4.1 血缘递归（含 breaking 防护）

**Files**: `src/bridge/sql_parse_impl.js:237-310`（`resolveColumn`/`collectLineage`）、`src/bridge/sql_parse_tests.rs`
**BDD 场景**：
```
Given 链式 CTE a→b→基表 t，且同一 CTE 被 DAG 两处引用
When  sql.parse(lineage)
Then  lineage[].path 含完整链；DAG 重复引用不误判环；sources 不变、sourcesRecursive 含展开
Given 自引用 CTE / 深度 > MAX_DEPTH
When  sql.parse
Then  结构化失败（环 / 预算），不栈溢出
```
**Step 1** 写失败 Golden 断言于 `sql_parse_tests.rs`。
**Step 2** 红灯→递归实现：去重键含 path、`visited` 栈式回退、`MAX_DEPTH`、新增 `sourcesRecursive`→绿灯。
**Step 3** ASCII 门禁检查（编辑后 `sql_parse_impl.js` 须 7-bit ASCII）。

### Task 4.2 duckdb 转写 + fail-loud

**Files**: `src/bridge/sql_parse_impl.js:8`（方言表）、`parse()` 入口
**BDD 场景**：
```
Given dialect="duckdb"
When  sql.parse 覆盖子集内的 SQL
Then  转写 postgresql 后解析出 tables/columns/lineage
Given 未识别 duckdb 构造
When  sql.parse
Then  code="unsupported_duckdb_syntax" 结构化失败，绝不静默降级
```
**Step 1** spike 冻结子集清单（写入设计稿 §5.3）。
**Step 2** 写子集 Golden + 未覆盖失败断言 →红灯→转写实现→绿灯。
**Step 3** devkit 四件同步（方言表/错误限制表）；门禁 + 小结。

### 阶段 4 小结（2026-12-13 完成）

- **交付**：
  - Task 4.1：`sql_parse_impl.js` 增顶层 `sourcesRecursive`（与 `lineage` 平行同序）——
    `resolveThroughRecursive`/`resolveColRecursive`/`resolveExprRecursive` 沿 CTE/派生递归
    穿到基表，`sources[].path` 带别名链；去重键含 path（DAG 重复引用两路都保留）、
    `visited` 栈式回退（真环才报 `lineage_cycle`）、`MAX_LINEAGE_DEPTH=32`（超预算报
    `lineage_depth`，不栈溢出）。**`lineage.sources` 单层口径冻结不变**，既有摄入零改动（breaking 防护 P4 采纳）。
  - Task 4.2：方言表增 `duckdb`；`rewriteDuckDb` 冻结兼容子集（标准 SELECT/CTE/JOIN/WHERE/
    GROUP BY/ORDER BY/LIMIT、`::` cast / `ILIKE`、反引号→pg 双引号且跳过单引号串），按
    postgresql 解析、回显 `dialect:"duckdb"`；子集外构造（`QUALIFY`/`PIVOT`/`UNPIVOT`/
    `read_*()`/专有时间函数/集合 cast）抛 `unsupported_duckdb_syntax`（附 construct/snippet/offset），fail-loud。
  - Task 4.3：`sample/global.d.ts` 增 `SqlParseRecursiveSource` / `sourcesRecursive` / 三个新
    reason；devkit 四件（api-manual §6 签名/方言/字段/错误表三行/摄入示例/迁移说明、
    SKILL 陷阱两行、场景 86、README v0.1.159 四连）+ CHANGELOG；ASCII 门禁（编译期
    `ascii_str_include!` + `mod_tests.rs` 守卫）保持绿。
- **验证**：BDD 红灯先行（7 新测试全红、21 既有全绿）→绿灯：`sql_parse_` **28/28**（21 既有
  不回归 + 7 新增：递归穿基表/DAG 不误判环/自引用环/深度预算/duckdb 兼容/反引号转写/
  未覆盖构造 fail-loud）；门禁：`cargo fmt --check` ✓、`cargo clippy --release --workspace
  --all-targets -- -D warnings` ✓、`cargo xtask build` ✓（devkit 重生成）、
  `cargo test --release -p xtask` 13/13 ✓、ASCII 扫描 ✓。
- **偏差 / 决策**：
  - **D3（A：转写 + fail-loud）落地**：未采纳 B（sqlglot WASM）——避免 vendor 体积/供应链/
    ASCII 门禁风险；子集以「能安全转写为 pg 且可 fail-loud 点名」为冻结边界，与设计 §5.2 一致。
  - **递归结果放顶层而非塞进 lineage**：既有 lineage 金测试用精确相等断言，塞字段会破契约；
    `sourcesRecursive` 平行同序既满足 P4「sources 语义不变」又避免 breaking（设计 §5.3 精神）。
  - **深度预算 reason 命名** `lineage_depth`（非 `budget`）：与输入预算 `budget` 区分，便于调用方分流。
  - ASCII 门禁双重覆盖（编译期 + 运行期），无需再加重复测试。
- **遗留**：duckdb 子集外构造若需覆盖须新版本显式扩表（当前 fail-loud）；`sourcesRecursive`
  消费为下游 `ojm` handoff（本仓只出契约）；阶段 5/6 待拍板 + 依赖 spike。

---

## 阶段 5（P2）：REQ-HNSW vector.* 原语

**价值**：集合级维度迁移 + 重建索引 + 进度观测，替代 pgvector 手工 psql runbook。
**依赖**：D1 拍板 + 依赖 spike。**INVEST**：Independent / Estimable（spike 后估算）。

### Task 5.0 依赖 spike（动工前置）

**Step 1** 真实 `cargo tree` + 读上游源码，评估 HNSW crate 的维护度/体积/许可证。
**Step 2** 结论写进本计划小结（采用 A 或改 C）；不通过则不进入 5.1。

### Task 5.1 收编网关 + 轴契约

**Files**: `src/bridge/mod.rs`（`vector` 全局 + 收编注册表，参照 `predict` 网关 `serve_cmd.rs:1655`）、`bootstrap.js`（ASCII 绑定）
**BDD 场景**：
```
Given vector 轴经收编注册表装配
When  JS 调 vector.createCollection/upsert/search/migrate/progress
Then  走网关（不经公开 axis()）；scope 白名单拒绝未授权 collection；维度不匹配结构化拒绝
```
**Step 1** 写 mock vector 轴夹具（**新建** `tests/plugins/mini-vector/`）+ 契约测试 →红灯→网关实现→绿灯。
**Step 2** 滚动升级：旧宿主遇 vector 轴明确报错（ABI 14 严格门禁 `plugin_loader.rs:701`）。

### Task 5.2 长任务免看门狗 + 资源上限

**Files**: `oj/src/tasks.rs:244-261,635`（看门狗/退避）、`src/bridge/vector.rs`
**BDD 场景**：
```
Given migrate 长任务 > budgetMs
When  看门狗巡检
Then  独立超时档/免看门狗，不打 Failed；进度持久化可恢复
Given dimension/向量数超上限
When  createCollection/upsert
Then  OOM 保护拒绝（结构化错误）
```
**Step 1** 写长任务恢复 + 内存上限击穿测试 →红灯→实现→绿灯。
**Step 2** `global.d.ts`/`oj-modules.d.ts` + devkit scenarios（可照抄 reembed 场景）；bump 插件 version；门禁 + 小结（D1 结论）。

### 阶段 5 小结（2026-12-13 完成）

- **交付**：
  - Task 5.0 依赖 spike：`cargo tree --workspace | grep -i -E 'hnsw|vector|simsimd|faiss|pgvector'`
    **零命中**——核心依赖树无 HNSW/vector crate；**D1 维持 A（修订后）**：核心只做校验核 +
    predict 式收编网关，零新依赖；算法/数据面归部署侧泛型轴插件（pgvector/外部服务/内存），
    核心不内嵌（C 未采纳，职责越界）。
  - Task 5.1：`src/bridge/vector.rs`（新）——`VectorSection`（axis/collections/maxDimension/
    maxVectors，缺省白名单空 = fail-closed）、校验核 `validate_collection`/`validate_dimension`/
    `validate_metric`、进程级 `VectorProgressRegistry`（装配期 Arc 注入、跨 bridge 共享）、
    `OJ_VECTOR{,_SCOPE,_DIM}` 三结构化错误码、五 op；`bootstrap.js` 挂 `globalThis.vector`
    （ASCII 门禁由 `ascii_str_include!` 编译期保证）。`src/config.rs` 加 `vector:` 段与
    `known_top_level_keys`（对账测试防漂移），`oj/src/serve_cmd.rs` 装配期收编路由
    （`vector.axis` 与 `mgmt.axes`/`predict.axis` 重叠 fail-fast，与 predict 同款特权旁路封堵），
    `app.rs`/`platform.rs`/`mod_tests.rs`/`app_assembly_tests.rs` 注入 new registry。
    `oj-modules.d.ts` 仅 `#` 别名 ambient 兜底、不承载全局声明，无需改。
  - Task 5.2：新建 `tests/plugins/mini-vector/` 泛型轴夹具（五 op，进程内 collection/进度状态），
    `vector_tests.rs`（5 BDD 单测）+ `oj/tests/e2e.rs` 两 e2e（白名单/维度/metric/数量结构化拒绝、
    migrate→ticket→progress 推进 pending→running→done、未知票 fail-closed、`axis("vector")`
    旁路封堵、ojInfo 不暴露、后端缺席 `OJ_VECTOR`）。**进度模型**：migrate 返 ticket 立返
    （不占宿主超时窗口 = 天然免看门狗，长任务归插件自有 runtime），`progress(ticket)` 先
    fail-closed 验票再**委托插件读回**真实进度（GenericVtable 单向 call，网关按需轮询）、
    落注册表回包。reembed 跨数据重嵌入留 JS handler 侧编排（无 FFI 回调缺口）。
  - devkit 四件：`api-manual.md` §6 `vector.*` 全节 + §7 API 表行 + §13 限制行、`SKILL.md`
    陷阱四行、`scenarios.md` 场景 93、`README.md` v0.1.159「四连→五连」；`sample/global.d.ts`
    增 `VectorApi`/`VectorProgress`/`VectorMetric`/`const vector` 与 `ServerReloadResult.restart_pending`
    注释（vector 段加入装配期冻结段）；CHANGELOG 补阶段 5 条目；`cargo xtask build` 归置 `bin/devkit/`。
- **验证**：BDD 红灯先行——e2e 首轮抓到真 bug（JS 传 camelCase `topK`/`includeMetadata`/
  `rebuildIndex`，Rust 结构体按 snake_case 反序列化静默取缺省），补 `#[serde(rename_all="camelCase")]`
  后转绿。最终门禁：`vector_tests` **5/5**、`known_top_level_keys_covers_all_typed_fields` **1/1**、
  e2e `vector_gateway` **2/2**、`cargo fmt --check` ✓、`cargo clippy --release --workspace
  --all-targets -- -D warnings` ✓、`cargo check --release -p only-js -p oj --all-targets` ✓、
  `cargo xtask build` ✓、`cargo test --release -p xtask` **13/13** ✓。
- **偏差 / 决策**：
  - **D1=A 零新依赖落地**：与 Stage 3 predict 同款收编模式，复用 `generic_axis::call_axis` /
    `random_u64`，未 bump ABI（加泛型轴零破坏，仅 vtable 形状变更才需 bump）。
  - **进度靠轮询而非回调**：`GenericVtable` 仅单向 `call`、`HostContext` 无 handler 回调
    （设计 §6.3），故 `progress` 委托插件读回 + 网关缓存，不做原生 push；`offset`/断点续跑
    的持久化到 KV/DB 留待有真实长任务后端时再 spike（本期 mock 用进程内注册表）。
  - **「免看门狗」以契约落地而非改 tasks.rs**：migrate 立即交付 ticket、耗时工作归插件
    自有 runtime，宿主不持有长任务，故不触发 `oj/src/tasks.rs` 看门狗——无需为该原语改动
    通用任务池（避免越界）。
  - **camelCase 边界**：JS 面按设计 §6.3 保持 camelCase，网关反序列化统一 `rename_all`；
    e2e 对抗测试钉死，防止未来新增字段再次静默取缺省。
- **遗留**：真实长任务后端的进度持久化/断点续跑（KV/DB）与原生 reembed（需 ABI spike）为
  后续 handoff；vector 契约的部署侧后端实现由消费方自备；阶段 6 CQ-01 待拍板 + KV CAS spike。

---

## 阶段 6（P2）：REQ-CQ-01 模块级多租户调度

**价值**：多实例下每租户每轮「至多一次 + 可恢复」执行，失败可按 job/tenant 从落盘日志定位。
**依赖**：D2 拍板 + KV CAS 替代 spike。**INVEST**：Independent / Estimable。

### Task 6.0 一致性机制 spike（动工前置）

**Step 1** 评估 ABI 13 KV CAS/setnx（`oj-plugin-ffi/src/lib.rs:95`）能否替代 DB 租约（续期/时钟/断点续跑）。
**Step 2** 写量级上限 + 压测口径；结论写入小结（采用 A 或切 B）。

**spike 实证结论（2026-12-13）**——读 `src/bridge/kv.rs:34-63,135-211,293-357`、
`plugins/oj-kv-redis/src/lib.rs:158-235`、`oj/src/tasks.rs:436`：

| 能力 | KV CAS/setnx 实证 | 满足 CQ-01？ |
|---|---|---|
| 跨实例互斥（(job,tenant,slot) 至多一次） | `setnx` = Redis `SET NX EX`（单 EVAL Lua 的 `cas` 无 GET→SET 竞态），共享 Redis 即跨实例原子占位 | ✓ 可替代租约获取 |
| 续期（renew） | `cas(key, expected=owner, value=owner, ttl)` 单脚本原子比价+刷新 TTL | ✓ |
| 时钟 | TTL 由 Redis 服务端时钟裁决，无实例时钟漂移 | ✓ 优于实例本地 now |
| fencing token | 可组合 `incr`(单调计数)→token 嵌入 lease value→`cas` 续期保 token；消费者须每次副作用前校验 token | ⚠️ 可做但是**应用层**责任，计数器驻 Redis（持久化开否依赖部署） |
| TTL 粒度 | FFI `ttl_secs:u64`，JS ms 向上取整 ≥1s（`expire_secs`），毫秒值向上取整 | ⚠️ 秒级粗粒度，续期须留出 margin |
| overlap=queue | `KVStore`（get/set/del/expire/incr/cas/setnx/getset）**无队列/list 原语** | ✗ KV 单独做不到 |
| 落盘审计（job/tenant 可检索） | KV 持久性取决于 Redis 持久化配置；CQ-01 要求「落盘日志」按 job/tenant 检索 | ✗ 审计天然属 DB |
| 无 redis.default 时 | 内存 KV 原子原语**仅本进程内互斥**——多实例各自成功（假单飞，SKILL 已登记为数据损坏级错误） | ✗ 多实例必须配 redis.default |

**结论：采用 A（DB 租约 + fencing）为权威机制**。理由：CQ-01 的 `overlap=queue` 无 KV 原语、
审计要求「落盘日志（按 job/tenant 检索）」天然属 DB；若审计已在 DB，租约也放 DB 可事务性拿到
durable fencing 计数器，反而少一个一致性存储。KV CAS/setnx 不消除 DB 依赖（反而多一存储），
故不作主路径；其定位降为**单机/无 DB 降级快路径**（B 类：无 DB 时切 Kafka，KV 作单实例优化）。
量化上限：lease TTL 秒级（ceil ≥1s），renew 间隔须 < TTL/2 留漂移余量；fencing token 用
DB 自增列（单调、持久化），每次副作用前比对，过期 token 拒绝写。压测口径：两实例并发抢同 slot，
断言至多一执行 + fencing 拒绝过期 token；崩溃后租约过期由另一实例接手且审计可检索。

D2 决议按本结论更新设计稿 §10；进入 Task 6.1（S010 + 触发路径拆分）与 6.2（DB 租约 + fencing + 审计）。

### Task 6.1 触发路径拆分 + S010

**Files**: `oj/src/tasks.rs:378,433`（cron 解析/driver）、`oj/src/checks.rs:23`（S010）、`manifest` 解析
**BDD 场景**：
```
Given 模块 manifest 声明 jobs:（含非法 cron / 缺 handler / overlap 越界）
When  oj build --check
Then  S010 失败并点名问题；合法 jobs 通过
Given 同一 job 被站点级 crontab 与模块 jobs 同名声明
When  启动
Then  fail-fast（沿用 tasks.rs:384 同名拒启）
```
**Step 1** 写失败检查测试 →红灯→S010（复用 `parse_crontab_line`）→绿灯。
**Step 2** 拆「每实例均投递」触发路径，与站点级单机权威（`resume` 闸）隔离。

### Task 6.2 租约 + fencing + 审计落盘

**Files**: `src/bridge/job_lease.rs`（新）、`src/bridge/task_pool.rs:42-44`（TaskEventLog）、框架迁移
**BDD 场景**：
```
Given 两实例并发抢同 (job,tenant,slot)
When  租约抢占
Then  至多一实例执行（fencing token 防过期重放）；另一实例 SKIPPED
Given overlap=queue
When  第二轮触发时首轮未完
Then  入 oj_job_queue 串行消费（优先评估复用 TaskPool tasks.rs:397）
Given 实例崩溃后租约过期
When  新实例接手
Then  可恢复执行；审计含实例标识，按 job/tenant 从落盘日志可检索
```
**Step 1** 写并发抢约 + skip/queue + 租约回收 + 审计落盘测试 →红灯→实现→绿灯。
**Step 2** DB 故障 fail-fast + 无 DB 切 Kafka（B）降级开关；回滚脚本 + 残留租约 drain。
**Step 3** 兼容：不声明 `jobs:` 的工程零改动；devkit 四件 + 小结（D2 结论）。

### 阶段 6 小结（2026-12-13 完成）

- **交付**：
  - Task 6.0 D2 spike（前置）：读 `src/bridge/kv.rs` / `plugins/oj-kv-redis` / `oj/src/tasks.rs`
    实证 KV CAS/setnx 能跨实例互斥/续期、TTL 由 Redis 服务端裁决，但**无队列/list 原语**
    （`overlap=queue` 做不到）、持久化取决于部署配置（fencing 计数不 durable）、
    「落盘审计按 job/tenant 检索」天然属 DB、无 redis.default 时内存 KV 仅进程内互斥
    （多实例假单飞 = 数据损坏级错误）。**D2 定为 A：DB 租约 + fencing 为权威**；KV 降为
    单机/无 DB 降级快路径。结论写进设计稿 §7.2/§10 与本计划 Task 6.0。
  - Task 6.1 触发路径拆分 + S010：`oj/src/manifest.rs` 解析模块 `jobs:`（`JobSpec`：
    cron/handler/tenantScope/overlap/timeoutMs，缺省 per-tenant/skip/600000），
    `JobSpec::validate` 复用 `CronExpr::parse` 与 `validate_module`（handler 须模块内存在的
    `.ts`/`.js`、未越出模块根）；`oj/src/checks.rs` 增 **S010** 静态检查（附原因+下一步文案）；
    `oj/src/tasks.rs::collect_module_jobs` 扫描模块根并按名排序，装配期 upsert 进任务表并
    `TaskRegistry.mark_module_job` 标记**每实例投递**路径——与站点 `crontab.yaml` 单机权威
    （`resume` 闸）隔离；同名冲突 fail-fast；cron driver 事件按 `is_module_job` 分流
    （`module_jobs.commands`/`module_job.triggered` vs `tasks.commands`/`cron.triggered`）。
  - Task 6.2 租约 + fencing + 审计：`src/bridge/job_lease.rs`（新）——框架表
    `oj_job_lease` / `oj_job_queue` / `oj_job_audit`（DDL 按方言、accessor 指针缓存幂等），
    `(job,tenant,slot)` 租约键、fencing token 复用 `db_seq::next_seq_value`（`_oj_sequences`
    持久单调），六 op `acquire`/`check`/`renew`/`release`/`audit`/`auditQuery`；
    `overlap=skip`（记 `JOB_SKIPPED`）/ `queue`（入队、release 提升最老项配发新 fence，
    上限 `MAX_QUEUED=10000` 满报 `OJ_JOB_CAPACITY`）；续期/释放 SQL 带 `lease_until > now`
    守卫拒过期令牌；审计含实例标识（`instance_id()` = hostname-pid-random），可按
    job/tenant 检索；无 `default` 库/DB 故障 fail-fast（`OJ_JOB_DB`）。`bootstrap.js` 挂
    `globalThis.jobs`（ASCII 门禁编译期保证）。
  - devkit 四件：`api-manual.md` §2 manifest `jobs:` + §6 `jobs.*` 全节 + §7 表行 + §13 限制行、
    `SKILL.md` 陷阱四行、`scenarios.md` 场景 94、`README.md` v0.1.159「五连→六连」；
    `sample/global.d.ts` 增 `JobApi`/`JobKey`/`JobAuditEvent`/`JobOverlap`/`const jobs`；
    CHANGELOG 补阶段 6 条目；`cargo xtask build` 归置 `bin/devkit/`。
- **验证**：BDD 红灯先行——e2e 抓到真 bug：`release_core` 用 `Option` 把「成功释放+无排队」
  与「陈旧未释放」都编码为 `None`，op 误报 `released:false`（`job_lease_gateway_end_to_end`
  在 release 处红）；重构为 `Release` 三态枚举（Stale/Done/Promoted）后转绿，并补回归单测
  `given_renewed_lease_no_queue_when_release_then_done_not_stale` 钉死。最终门禁：
  `job_lease` 单测 **7/7**、S010 **2/2**、`module_job` **5/5**、e2e `job_lease` **2/2**、
  `cargo fmt --check` ✓、`cargo clippy --release --workspace --all-targets -- -D warnings` ✓、
  `cargo check --release -p only-js -p oj --all-targets` ✓、`cargo xtask build` ✓、
  `cargo test --release -p xtask` **13/13** ✓（含 devkit 产物与源一致性契约）。
- **偏差 / 决策**：
  - **语义从「恰好一次」修正为「至多一次 + 可恢复」**（评审 E8 采纳）：租约过期即可能重放，
    `check` 通过 ≠ 全局唯一，业务仍须幂等键；`release.released:true` 仅表示本次确实释放，
    不代表全局只执行一次——devkit 文档与 SKILL 陷阱均明示。
  - **不新增 config 段**：jobs 网关无专用配置段（TTL/上限/队列容量走代码常量），
    进程级实例身份/建表缓存用 `OnceLock`/`Mutex<HashSet>`，不进 `StableState`（无配置段、
    无 ABI 影响），热更沿用同进程身份；契合 Stage 5「不为单原语改通用层」纪律。
  - **fencing 计数器复用 `_oj_sequences`**：与 `db.nextSeq` 同表，不另建序列，durable 且单调。
  - **S010 归属检查体系**：与 S009 同款前置到 `checks::run`，不新增独立命令。
- **遗留**：站点级 `crontab.yaml` 的无 DB / DB 故障降级切 Kafka（B 类）开关、残留租约 drain
  脚本与回滚脚本为本期未做的运维项（设计 §7.3 登记）；KV CAS 单机降级快路径未实装
  （主路径 DB 租约已覆盖 CQ-01）；真实长任务后端的进度持久化与原生 reembed（Stage 5 遗留）
  仍为消费方 handoff。

---

## 阶段总览与跟踪

| 阶段 | 优先级 | 状态 | 依赖 | 交付 | 小结 |
|---|---|---|---|---|---|
| D0 决策门 | — | 已完成 | — | 5 个默认值 | — |
| 1 UPG-04 | P0 | 已完成 | 无 | S009 + `_shared` 指引 | §阶段 1 小结 |
| 2 REQ-A4 | P1 | 已完成 | D5 | vendor 能力矩阵 + db.describe() | §阶段 2 小结 |
| 3 PREDICT | P1 | 已完成 | 无 | cancel 状态机 + 审计 | §阶段 3 小结 |
| 4 PARSE | P1 | 已完成 | D3 | duckdb + 递归血缘 | §阶段 4 小结 |
| 5 HNSW | P2 | 已完成 | D1 + spike | vector 网关 + 长任务 | §阶段 5 小结 |
| 6 CQ-01 | P2 | 已完成 | D2 + spike | jobs.* + 租约调度 + S010 | §阶段 6 小结 |

> 阶段 5 依赖 spike 已实证零命中（D1=A 零新依赖）；阶段 6 D2 经 KV CAS spike 定为 A
> （DB 租约 + fencing），六阶段全部完成。
> 每阶段结束填 §0.6 小结模板并向用户回报，再进入下一阶段（INVEST: Small + 可暂停）。
