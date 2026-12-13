# oj-bin 升级链路缺口方案设计（UPG-04 + 平台能力 5 项）

> 日期：2026-12-13
> 来源：`oj-wiki-docs/docs/upstream-issues/2026-12-10-ojm-0.2.104-upgrade-gaps.md`
> 范围：仅 oj-bin 本仓。UPG-01/02/03 根因在 oj-module（ojm CLI），本方案不含 ojm 侧改动，但列出衔接责任（§8 产品-1）。
> 基线：`oj 0.1.158`（`oj/Cargo.toml`）/ `ABI_VERSION=14`（`oj-plugin-ffi/src/lib.rs:104`）。
> 状态：**四路评审完成（需修正后通过）→ 已按评审意见修订**。评审处置记录见 §9。
> 四路角色：高级架构师 / 专家工程师 / 产品 / 运维经理（2026-12-13 并行只读评审）。

---

## 1. 背景与核实结论

下游清单分两部分：UPG-01~03 是 ojm CLI 侧问题（init 漏依赖、global.d.ts 双源、缺一键升级），按「只改本项目」规矩不在本方案内；本方案覆盖 oj-bin 侧可改的 6 项。

动手前对每条下游描述做了实码复核，以下出入必须在 design 阶段就纠正：

| 项 | 下游说法 | 实码结论（0.1.158） |
|---|---|---|
| UPG-04 | `oj build` 才暴露跨路由 import | 更糟：`oj build --check` 在 `build_cmd.rs:110` 提前 return，不跑 api.ts 守卫；`guard_no_api_imports` 只在 `build_one:500` 调用；`oj test` 同样不跑 |
| REQ-A4 | 需 `describe()` 透出 vendor dialect | `describe()` 槽已存在（ABI 12 起），但工厂级无连接上下文；`DialectInfo::to_wire()`（`src/bridge/dialect_caps.rs:72`）只出 `{dialect,capabilities}`，无 vendorDialect 字段；`db_import.rs:1282` **已用** `require_known_dialect(da.dialect_info())`，非裸 `dialect()` |
| REQ-PREDICT | 建议 `cancel(ticket)` | ticket 机制已有（`predict.rs:192` 生成、:414 回显校验）；超时是宿主侧放弃等待（:366），无 ticket 状态注册表，无 cancel 落点 |
| REQ-PARSE | duckdb 不支持、血缘单层 | 属实：`sql_parse_impl.js:8` 冻结方言表无 duckdb；:178 单层 pass-through；血缘去重按 `table.column`（:267）会合并不同 path |
| REQ-HNSW / CQ-01 | 平台无原语 | 属实：无 vector op；仅站点级 `crontab.yaml` + cron driver（单机权威，`tasks.rs:433`），无模块 `jobs:`；ABI 13 已加 KV CAS/setnx（`oj-plugin-ffi/src/lib.rs:95`） |

核实手段：Grep/Read 实码 + `CHANGELOG.md` v0.1.158 节；未采信下游文档的「现状」描述作为实现依据。

---

## 2. UPG-04：api.ts import 守卫前移 + 修复指引（P0）

### 2.1 现状

- 守卫实现：`guard_no_api_imports`（`oj/src/build_cmd.rs:971`），纯函数，收 `&[(String,String)]`（相对路径+源码），扫全部本地 specifier（相对 + 别名 `#x`/`#/x`），目标 basename 为 `api` 即拒。
- 调用点缺失：`build_cmd.rs:103` 的 `checks::run` 跑 S001–S008（不含该守卫）；:110 `--check` 提前 return；:500 `build_one` 才调用。故 `--check` 与 `oj test` 都拦不住。
- 文案无修复指引；`specifier_spans`（`import_scan.rs:15`）覆盖字面量 `import("…")`，但非字面量 `import(v)` 不识别；`./api.ts?x=1` 因 `strip_suffix` 漏检（`build_cmd.rs:978-982`）。
- 检查面差异：旧 guard 只扫当前模块 `collect_module(&mdir)`（`build_cmd.rs:490`），`checks.rs:358` 的真实加载函数是 `collect_ts`（全模块面，fixtures/node_modules 排除）。

### 2.2 方案取舍

- **A（本期采用）**：守卫并入 `checks::run` 作为 **S009**，一次改动覆盖 `oj build` 与 `oj build --check`。加载器下沉为共用函数（避免 `build_cmd↔checks` 循环依赖）。
- **P1（本期）**：dev 启动期拦截复用 `oj build --check`（成本最低、命中下游最痛点「dev 全程绿灯」）； oj-bin 提供快速检查入口，ojm dev 调用为衔接项。
- **P2（后续）**：`oj test` 前置拦截——单 handler 执行无全模块源码上下文，接入成本高，本期不承诺。

### 2.3 设计

1. `guard_no_api_imports` 提为 `pub(crate)`；`checks.rs::run` 增 S009 分支（用 `collect_ts` 读源码组装 `&[(String,String)]` 后调用）；`build_one` 内旧调用移除，保留单一真源。
2. 错误文案对齐 S001–S008 的「原因/下一步」格式：
   ```
   S009: {rel} imports {spec} (api.ts 是路由入口，不可被 import)
     下一步：共享逻辑下沉至 src/<module>/api/_shared/*.ts，路由入口只导出 handler
     （见 docs/devkit/api-manual.md §…）
   ```
3. 修复 `strip_suffix` 漏检：specifier 先剥 query/hash（?x=1、#frag）再判 basename。
4. 动态 import：字面量 `import("…")` 已覆盖；非字面量 `import(v)` 列为**接受风险**（文档如实声明），或以 deno_ast 扩面作为后续项。
5. 同步 S* 编号说明（`checks.rs:1`、`build_cmd.rs:101` 由 S001–S008 改为含 S009/S010）。文档同步：`docs/devkit/` 四件 + `docs/superpowers/specs/2026-09-15-module-import-alias-design.md` 补 S009；跨仓 `ojm-module-dev/manual.md §1.7` 由 ojm 负责补红线。

### 2.4 测试矩阵与验收

- `build_cmd_tests.rs`：`--check` 模式拒绝 + 文案含 `_shared` 断言；扫描面扩为全模块后合法 `_shared/validate` 不误报、npm 裸包 `pkg/api` 不误报。
- 对抗：别名 `#/m/api`、`.js` 后缀、`./api.ts?x=1` query 绕过、字面量 `import("./api.ts")`。
- **验收（用户可感知）**：含跨路由 api.ts import 的工程在 `oj build --check` 阶段即失败并输出 `_shared` 下沉指引；dev 启动期同类拦截（衔接 ojm）。
- **衔接责任（ojm）**：核实 `ojm api --check` 是否委托 `oj build --check`；若否，作为 ojm handoff 项，本仓无法独立达成下游 §71 验收口径。

---

## 3. REQ-A4：vendor dialect 透出（P1）

### 3.1 现状

- `ABI_VERSION=14`；工厂级 `describe()` 自 ABI 12 起存在（`oj-plugin-ffi/src/lib.rs:92`），无参数、返回固定 JSON。
- JDBC 插件 `describe()` 返回 `{"dialect":"jdbc","capabilities":[...]}`（`lib.rs:391`）；`dsn.rs:100` 已识别七方言但仅诊断。
- `DialectInfo::to_wire()`（`src/bridge/dialect_caps.rs:72-96`）只出 `{dialect,capabilities}`；`caps_from_json`（:148）用 `obj.get`，新增字段被静默忽略。
- `db_import.rs:1282` 已用 `require_known_dialect(da.dialect_info())`；裸 `dialect()` 在 detached 任务会 panic 卡死（:1278-1280 注释），禁止 per-request 调用。

### 3.2 方案取舍

- **A（修订后采用）**：`describe()` JSON 从单 `capabilities` 扩为 **`vendorDialect → capabilities` 矩阵**（工厂级 describe 无连接上下文，单字段无法表达 per-DSN 能力差异）；扩展 `DialectInfo` 并在装配期冻结存储；新增 JS `db.describe()`。cfg JSON 演进，但未改 repr(C) 字段 → **ABI bump 结论改为「需复核」**：若矩阵无法在现有 JSON 槽表达，再评估 ABI。
- B：`Dialect` enum 加 `Jdbc(String)`。类型安全但 match 臂爆炸 + 跨 FFI 枚举表示重审，**不采纳**。
- C：配置静态声明。易漂移、违背单一真源，**不采纳**。

### 3.3 设计

- JDBC 插件：`describe().vendorCapabilities` 按七方言给出能力矩阵，保留 `dialect:"jdbc"` 兼容；bump `oj-db-jdbc` version。
- 核心：扩展 `DialectInfo`（增 `vendorDialect` + `vendorCapabilities`），装配期冻结；新增 `op_db_describe` → `db.describe()` → `{dialect, vendorDialect, capabilities, idQuoting}`。
- `idQuoting` **复用既有词表**（`returning/two_step/none`），不造第二套语义。
- 回退：旧插件无该字段时用冻结的 `dialect_info().name` 回落，禁止 per-request `dialect()`。
- 门控迁移：`db.catalog`/`db.listTables`/`db.import` 的可用性判定逐条改走冻结 `dialect_info()` + 能力矩阵（现状已部分完成，需核 catalog/listTables 具体判定面）；vendor 值仅用于能力路由，不进 SQL 标识符拼接。

### 3.4 测试矩阵与验收

- 七方言逐条 `describe()` 断言 vendorCapabilities（落 `plugins/oj-db-jdbc/src/dsn_tests.rs`）。
- 旧插件回落不回归；catalog/import 门控回归；对抗：vendorDialect 注入 SQL 片段不进标识符拼接。
- **验收**：下游 `db.catalog` 在七方言下走统一面，无需各模块手写 `information_schema`。

---

## 4. REQ-PREDICT：取消语义（P1）

### 4.1 现状

- `predict.run` 三闸（引擎在位 / dataScope 白名单 / consent）→ 审计 → generic axis `run`（`predict.rs`）；ticket 每调用随机 u64（:192），引擎回显校验（:414）。
- 超时宿主侧放弃等待（:366），引擎继续占资源；`StableState` 只有 `predict_section`/`predict_axes`（`mod.rs`），**无 ticket 状态注册表**；op 池无 `spawn_local` 的 LocalSet 上下文（`inspector.rs:112` 另建）。

### 4.2 方案取舍（评审后修订）

- **A（采用）**：契约增 `cancel({ticket})`，走 generic axis JSON 方法分发（不动 FFI）；**有界同步 await**（≤1s 预算）替代 fire-and-forget，生命周期确定；新增 cancelled-ticket 注册表（在 `StableState`，首次 checkout 前注入，避免 `Arc::get_mut` panic）用于迟到结果丢弃。
- **B（提升为并行必选项）**：`predict.serverTimeoutMs` 透传 deadline，引擎自中断——原痛点（第三方 KumoRFM 引擎继续占资源）A 方案无法单方面保证，B 兜底。
- C：宿主强杀引擎。外部引擎独立进程无 handle，**不采纳**。

### 4.3 设计

- 注册表：`CancelledTicketRegistry`（Arc，装配期注入 `StableState`）；cancel 时登记 ticket；引擎结果回来时比对登记，命中即丢弃并审计 `status=cancelled_late`。
- 契约：`run` 入参增可选 `deadlineMs`；`cancel({ticket}) → {cancelled:boolean}`；引擎须幂等、未知 ticket 返回 false。
- 鉴权：cancel 复用 owner/tenant 门（`src/bridge/audit.rs:194` 形态），防止任意调用方取消他人 ticket。
- 宿主：超时分支先审计 `status=timeout`，再有界 await cancel（≤1s，独立预算，不阻塞主响应语义明确）；不实现 cancel 的引擎记 `capabilityMissing` 并依赖 B 兜底。
- JS：`predict.cancel(ticket)`；trace 增 `cancelled` 字段；审计 detail 增 cancelled 实况供告警，仍零凭据（pqlSha256 前 12 hex / ticket / sources / status）。
- 文档：`docs/plugins/predict.md` 引擎契约（含引擎实现责任方与验收）+ devkit 四件；bump `oj-predict` version。

### 4.4 测试矩阵与验收

- mock 引擎记录 cancel；重复 cancel 幂等；取消后迟到结果丢弃（注册表命中）；不实现 cancel 的引擎不回归（capabilityMissing + B 兜底）；跨 owner cancel 被拒；cancel 超时有界（≤1s）。
- **验收**：调用 `predict.cancel(ticket)` 或超时后，引擎侧资源占用可观测回收（mock 实证 + 第三方引擎契约验收）；审计可按 ticket 检索 cancelled 实况。

---

## 5. REQ-PARSE：duckdb 方言 + 递归血缘（P1）

### 5.1 现状

- `sql.parse` 在 `src/bridge/sql_parse_impl.js`，vendored node-sql-parser 5.4.0（2.5MB，lazy ESM，7-bit ASCII 门禁）。
- 方言表冻结（:8），无 duckdb；未知方言结构化拒绝。血缘单层 pass-through（:178）；去重按 `table.column`（:267-270），链式 CTA 不同 path 会被合并。

### 5.2 方案取舍

- **A（采用）**：duckdb 走「转写 postgresql 再解析」+ fail-loud（未识别构造 `unsupported_duckdb_syntax`，绝不静默降级）。
- B：sqlglot WASM。方言全但 vendor 体积 + lazy ESM + ASCII 门禁 + 供应链风险，需依赖 spike 对照，**本期不采纳**。
- C：只报错，不满足诉求。

### 5.3 设计（评审后修订）

- 血缘递归：`resolveColumn` 沿 `cteDefs` 递归；**去重键含 path**（避免不同 path 被 `table.column` 合并）；**`visited` 栈式回退**（区分 DAG 重复引用 vs 真环，避免误判）；`MAX_DEPTH` 防栈溢出；输出新增 `lineage[].path` 链。
- **sources 语义（breaking 识别）**：递归后 `sources` 由「单层边界名」展开会变语义 → **保留 `sources` 原义不变**，新增 `sourcesRecursive` 字段承载递归结果，附迁移说明；api-manual §1761 既有摄入继续读 `sources`。
- duckdb rewrite：覆盖子集 spike 后冻结；未命中结构化失败附 `dialect:"duckdb"` 与片段位置。
- ASCII 门禁：`sql_parse_impl.js` 编辑后必须 7-bit ASCII 合规，加检查进测试。

### 5.4 测试矩阵与验收

- 链式 CTE、嵌套派生表、自引用 CTE（环检测）、DAG 重复引用（不误判环）、`MAX_DEPTH` 击穿、`sources` 不变 + `sourcesRecursive` 断言；ASCII 检查。
- duckdb 已覆盖子集 Golden + 未覆盖构造结构化失败；现有 golden 不回归。
- **验收**：DuckDB 查询历史可解析出 tables/columns/lineage；链式 CTE 血缘穿透到基表且 `sources` 兼容。

---

## 6. REQ-HNSW：vector.* 原语（P2，需架构拍板）

### 6.1 现状

- 无 vector op/轴；无集合级 HNSW 建索引、维度迁移、re-embed 联动、进度观测。

### 6.2 方案取舍（评审后修订）

- **A（修订后采用）**：核心提供 `vector` 全局 + **predict 式特权网关**（不是 ldap 式 typed 轴，也不裸开公开 `axis()`）——`ldap` 是 typed 轴（`plugin_loader.rs:636`），predict 是收编通道（`serve_cmd.rs:1655` 注释「axis() 不可达，仅经 predict.run 网关触达」）。vector 复用同款收编：scope/consent-like 门禁，不经公开 axis()。加轴零 ABI 破坏仍成立（仅 vtable 形状变更才 bump）。后端接 pgvector / 外部服务 / 内存。
- B：`DataAccessorVtable` 加 vector 方法。ABI bump 成本高，**不采纳**。
- C：核心内嵌纯 Rust HNSW。职责越界，需依赖 spike，**本期不采纳**。

### 6.3 接口草案（范围收窄）

```js
await vector.createCollection({name, dimension, metric:"cosine"|"l2"|"ip"});
await vector.upsert({collection, vectors:[{id, vector, metadata}]});
await vector.search({collection, vector, topK, filter, includeMetadata});
const ticket = await vector.migrate({collection, dimension, rebuildIndex:true});
vector.progress(ticket);  // {state, processed, total}
```
- `buildIndex` 折叠进 `migrate(rebuildIndex)`；高级调参后续。`reembed` 编排本期在 **JS 侧**（task handler 自行 upsert），避免 FFI 回调缺口（`GenericVtable` 仅单向 `call`，`HostContext` 无 handler 回调）；原生 reembed 若需要需单独 spike 并承认 ABI bump。

### 6.4 设计要点（运维意见闭环）

- `migrate` 走 task 池：**独立超时档 / 免看门狗**（现有 `tasks.rs:635` 会把长任务打 Failed，:244 退避需成功≥60s 才归零）；进度持久化到 KV/DB，断点续跑。
- 资源上限：dimension / 索引内存上限 + OOM 保护；声明重建期间是否在线可查。
- fail-closed：collection 名白名单（config/manifest）、维度一致性校验；向量操作不进 SQL 拼接。
- 滚动升级：ABI 严格相等（14）→ 声明「先升宿主后装插件」；旧宿主遇 vector 轴明确报错，不静默忽略。

### 6.5 测试矩阵与验收

- mock vector 轴（**新建夹具**）+ 契约；维度不匹配拒绝；重建幂等；进度任务恢复；免看门狗档验证；内存上限击穿。
- 对抗：collection 名注入、维度越界、reembed handler 超时/抛错。
- **验收**：集合级维度迁移 + 重建索引 + 进度观测可用，替代 pgvector 手工 psql runbook；附可照抄 reembed 场景（devkit scenarios）。

---

## 7. REQ-CQ-01：模块级多租户定时调度（P2，需架构拍板）

### 7.1 现状

- 站点级 `crontab.yaml` + cron driver（`oj/src/tasks.rs:433`）刻意**单机权威、防重复触发**（`resume` 闸）；Kafka `bus.subscribe(group)` 可做消费者组。
- ABI 13 已加 KV CAS/setnx/get_set（`oj-plugin-ffi/src/lib.rs:95`）。无模块 `jobs:`。

### 7.2 方案取舍（评审后修订）

- **A（采用，D2 已定）**：DB 租约（唯一键 + fencing token + 租约续期）。语义从「恰好一次」修正为 **「至多一次 + 可恢复」**（租约过期即可能重放，需幂等/fencing）；DB 已是信任根；代价是新表 + 迁移 + 写压力。KV CAS 替代 spike 已完成（见 §10 D2）：KV 能做互斥/续期但缺队列原语、落盘审计属 DB、fencing 计数驻 Redis 不 durable——故**不替代主路径**，定位为单机/无 DB 降级快路径。
- B：Kafka consumer group + cron driver 投递。at-least-once，语义弱于 A，依赖 Kafka；作为无 DB 部署的降级开关。
- C：Redis SETNX。语义弱，**不采纳**。

### 7.3 设计（评审意见闭环）

```yaml
# src/<module>/manifest.yaml
jobs:
  nightly_report:
    cron: "0 2 * * *"
    handler: "jobs/nightly.ts"
    tenantScope: per-tenant
    overlap: skip            # skip | queue
    timeoutMs: 600000
```
```js
schedule.register({job:"nightly_report", tenantScope:"per-tenant", overlap:"skip"});
```

- **触发路径拆分**：新增「每实例均投递」的 job 触发路径，与站点级 crontab 单机权威隔离，说明与 `resume` 闸交互；S010 的 cron 校验**复用** `task_pool::parse_crontab_line`（`tasks.rs:378`），勿另写正则。
- 租约表 `oj_job_lease(job, tenant, slot, lease_until, fence, status)` + `oj_job_queue`（overlap=queue，优先评估复用 `TaskPool` `tasks.rs:397`）；框架迁移管理，不进业务 schema。
- 一致性：fencing token + 租约续期；语义表述改为「至多一次 + 可恢复」，业务必须幂等。
- 审计持久化：`JOB_TRIGGERED/SKIPPED/DONE` 走可落盘 `TaskEventLog`（`task_pool.rs:42`）或外部 sink，带实例标识，按 job/tenant 可检索；进程内环形缓冲（`audit.rs:15`）重启即失，仅作实时面。
- 写依赖降级：给出写量级上限与压测口径；无 DB 时切 B（Kafka）/C 降级开关；DB 故障 fail-fast。
- 回滚：补迁移回滚脚本 + 残留租约/队列 drain 步骤。
- 兼容边界：不声明 `jobs:` 的既有工程零改动。
- S010 检查 `jobs:` 合法性（cron 表达式、handler 存在、overlap 枚举）。

### 7.4 测试矩阵与验收

- 多实例并发抢租约（同 slot 至多一实例）；skip/queue；租户隔离；租约超时回收 + fencing；与站点 crontab 共存/同名冲突；审计落盘可检索；回滚 drain。
- **验收**：多实例下每租户每轮至多一次执行、可恢复；失败可按 job/tenant 从落盘日志定位。

---

## 8. 评审总体结论

| 角色 | 结论 | 关键阻塞项 |
|---|---|---|
| 高级架构师 | 需修正后通过 | A4 能力粒度/ABI 结论、CQ-01 cron 复用冲突、HNSW 轴类比与暴露面 |
| 专家工程师 | 需修正后通过 | cancel 状态机无落点、describe 字段落点、re-embed 回调缺口 |
| 产品 | 需修正后通过 | UPG-04 验收依赖 ojm、dev 期拦截缺位、global.d.ts 同步遗漏、血缘 breaking、cancel 责任悬空 |
| 运维经理 | 需修正后通过 | 审计持久化、DB 写依赖降级、vector 长任务内存/看门狗、cancel 鉴权 |

四路均判定「需修正后通过」，无「不通过」。本版已对上述阻塞项逐条闭环（见 §9）；剩余为待拍板分叉（§10），不阻塞进入实现计划，但两个 P2 大项须在拍板后再动工。

---

## 9. 四路评审处置记录（逐条）

> 处置原则：不全盘照做。采纳的修正设计，不采纳/部分采纳的写明理由。

### 高级架构师（6 条）

| # | 意见摘要 | 处置 | 理由 | 变更位置 |
|---|---|---|---|---|
| A1 | A4 工厂级 describe 无连接上下文，单字段无法表达 per-DSN；"无 ABI bump"过早 | **采纳** | describe 无参，能力矩阵才够；ABI 结论改「需复核」 | §3.2/3.3 |
| A2 | CQ-01「复用 cron driver」与单机权威冲突；S010 须复用 parse_crontab_line | **采纳** | 拆每实例触发路径，cron 校验复用既有解析器防漂移 | §7.3 |
| A3 | HNSW「类比 predict/ldap generic axis」事实有误；re-embed 跨数据须门禁 | **采纳** | ldap 是 typed 轴、predict 是特权网关；改 predict 式收编 + scope 门禁 | §6.2 |
| A4 | S009 扫描面变更未论证（单模块→全模块）；动态 import 面 | **采纳** | 补加载器下沉与扫描面说明 | §2.1/2.3 |
| A5 | 新表前未评估 ABI 13 KV CAS | **采纳** | 补 spike 前置 | §7.2/§10 |
| A6 | fire-and-forget cancel 生命周期踩 ReqState 重置 | **采纳** | 改有界同步 await + 注册表 | §4.2/4.3 |

### 专家工程师（9 条）

| # | 意见摘要 | 处置 | 理由 | 变更位置 |
|---|---|---|---|---|
| E1 | cancel fire-and-forget 无落点；无 ticket 注册表/LocalSet | **采纳** | cancelled-ticket 注册表装配期注入；有界 await | §4.1/4.3 |
| E2 | `db.describe()` 字段无处存（DialectInfo::to_wire 无该字段） | **采纳** | 扩展 DialectInfo + 装配期冻结；idQuoting 复用既有词表 | §3.3 |
| E3 | 现状失准：db_import 已用 require_known_dialect；回落危险 | **采纳** | 纠正现状；回退走冻结 dialect_info().name，禁 per-request dialect() | §1/§3.1/3.3 |
| E4 | re-embed 回调无 FFI 通道（GenericVtable 单向） | **采纳** | 本期 reembed 编排 JS 侧；原生回调单列 spike + ABI bump | §6.3 |
| E5 | 血缘三陷阱：去重按 table.column 合 path、全局 visited 误判 DAG 环、ASCII 门禁 | **采纳** | 去重键含 path、visited 栈式回退、MAX_DEPTH + ASCII 测试 | §5.3/5.4 |
| E6 | 函数名错（collect_ts 非 module_ts_files）、数据形状不符 | **采纳** | 修正函数名与 &[(String,String)] 组装；加载器下沉避循环依赖 | §2.1/2.3 |
| E7 | 动态 import 面：非字面量不识别；`api.ts?x=1` 漏检 | **部分采纳** | query/hash 剥离开修 bug（采纳）；非字面量 import 列为接受风险（不扩面，成本/收益不划算） | §2.1/2.3 |
| E8 | 「恰好一次」过强；S* 编号仍是 S001–S008 | **采纳** | 改「至多一次+可恢复」+ fencing；同步编号说明 | §7.2/§2.3 |
| E9 | vector mock 夹具缺；七方言断言落 dsn_tests.rs | **采纳** | 注明新建夹具与测试归属 | §6.5/§3.4 |

### 产品（10 条）

| # | 意见摘要 | 处置 | 理由 | 变更位置 |
|---|---|---|---|---|
| P1 | UPG-04 验收口径依赖 ojm api --check，本仓无法独立达成 | **部分采纳** | 核实委托关系；本仓交付 `oj build --check` 门禁，ojm 衔接列为 handoff（不改 ojm，守规矩） | §2.4/§10 |
| P2 | dev / oj test 前置拦截列 P2 漏最痛点 | **部分采纳** | dev 期拦截提 P1（复用 --check）；oj test 维持 P2（无全模块上下文，成本过高） | §2.2 |
| P3 | 新增全局面未提 global.d.ts / oj-modules.d.ts 同步 | **采纳** | 列为新 API 必改同步项 + 发版门禁 | §10 |
| P4 | 递归血缘 sources breaking 未识别 | **采纳** | sources 不变 + 新增 sourcesRecursive + 迁移说明 | §5.3 |
| P5 | cancel 端到端责任缺位，有「为能力而能力」嫌疑 | **采纳** | B（serverTimeoutMs）提并行必选；文档定义引擎责任方与验收 | §4.2/4.3 |
| P6 | HNSW 范围过大 | **采纳** | 收窄 API，reembed JS 侧编排，附可照抄场景 | §6.3/6.5 |
| P7 | 优先级体系不完整（UPG-04 无 P 标记） | **采纳** | UPG-04 定 P0，P1 内按时效再排 | §2/§10 |
| P8 | 六项无「用户可感知验收标准」 | **采纳** | 每项补验收行 | §2–§7 |
| P9 | 文档同步面不全（jdbc.md、manual.md §1.7） | **采纳** | 列全同步面，跨仓标责任方 | §2.3/§10 |
| P10 | jobs 兼容边界与 S010 归属未声明 | **采纳** | 声明零改动边界 + S010 归检查体系 | §7.3 |

### 运维经理（6 条）

| # | 意见摘要 | 处置 | 理由 | 变更位置 |
|---|---|---|---|---|
| O1 | JOB_*/PREDICT_AUDIT 进程内审计重启即失，无法对账 | **采纳** | 走 TaskEventLog/外部 sink，带实例标识可检索 | §7.3/§4.3 |
| O2 | DB 租约强制写依赖，写放大/容量未估 | **采纳** | 写量级上限+压测口径；无 DB 切 B 降级；DB 故障 fail-fast | §7.3 |
| O3 | vector 长任务被看门狗打 Failed；大向量内存无上限 | **采纳** | 独立超时档/免看门狗；内存上限 + OOM 保护；在线可查声明 | §6.4 |
| O4 | predict.cancel 无鉴权；fire-and-forget 无法确认回收 | **采纳** | cancel 复用 owner/tenant 门；审计 cancelled 实况；B 兜底 | §4.3 |
| O5 | 滚动升级期新旧混跑；ABI 严格相等 | **采纳** | 声明先升宿主后装插件；旧宿主显式报错 | §6.4 |
| O6 | 新增表无回滚；残留租约拖慢回退 | **采纳** | 回滚脚本 + 残留 drain | §7.3 |

---

## 10. 待拍板分叉（评审后确认）

1. **REQ-HNSW 后端**：predict 式特权网关 + 泛型轴插件（A 修订）是否认可？C（核心内嵌 HNSW）需依赖 spike。
2. **REQ-CQ-01 一致性机制**：**D2 已定（2026-12-13，经 KV CAS spike）= 采用 A（DB 租约 + fencing）为权威**。
   spike 实证：KV CAS/setnx 能做跨实例互斥/续期、TTL 由 Redis 服务端时钟裁决（无实例漂移），
   但 `KVStore` 无队列原语（overlap=queue 做不到）、落盘审计天然属 DB、fencing 计数器驻 Redis
   （持久化依赖部署）、内存 KV 仅进程内互斥（多实例假单飞）；若审计已在 DB 则租约放 DB 可事务性
   拿到 durable fencing 计数，反少一一致性存储。KV CAS 定位降为单机/无 DB 降级快路径（B 类）。
   协议：fencing token 用 DB 自增列，TTL 秒级（ceil ≥1s）、renew < TTL/2 留漂移余量，
   每次副作用前比对 token，过期拒写。证据与压测口径见实施计划 §Task 6.0。
3. **REQ-PARSE duckdb**：A（转写 + fail-loud）覆盖子集如何冻结？是否需 B（sqlglot WASM）spike 对照？
4. **UPG-04 ojm 衔接**：dev 期拦截提 P1 依赖 ojm 调用 `oj build --check`；需确认 `ojm api --check` 委托关系。
5. **REQ-A4 ABI**：能力矩阵若无法在现有 JSON 槽表达，是否接受 ABI bump（14→15）？

---

## 11. 通用落地约束（所有项）

- **优先级**：P0 = UPG-04；P1 = REQ-A4 / REQ-PREDICT / REQ-PARSE；P2 = REQ-HNSW / REQ-CQ-01（须先拍板 + 依赖 spike）。
- 版本：按 oj 版本分界 bump `oj/Cargo.toml` version + `Cargo.lock` + `CHANGELOG.md`；同步 S* 编号说明。
- **类型同步（新增全局面必改）**：`bin/devkit/global.d.ts` + `sample/global.d.ts` + `oj-modules.d.ts` 为新 API（`db.describe` / `predict.cancel` / `vector.*`）必改项，与 devkit 四件一并纳入发版门禁——下游 UPG-02 正是该文件漂移致 TS2304。
- 文档同步面：`docs/devkit/` 四件 + `docs/plugins/jdbc.md` + `docs/plugins/predict.md` + `docs/superpowers/specs/2026-09-15-module-import-alias-design.md`；跨仓 `ojm-module-dev/manual.md §1.7` 标 ojm 责任；`cargo xtask build` 归置 `bin/devkit/` + `cargo test --release -p xtask` 契约用例。
- 插件：`plugins/*` 任何改动 bump 该插件自有 version + `Cargo.lock` + CHANGELOG。
- 测试：新功能配「击穿尝试」对抗用例；clippy/fmt 门禁同 CI 口径（--release --workspace --all-targets）。
- 不自动提交：本设计文档及后续实现改动完成后等用户确认再 commit（CLAUDE.md 规矩）。
