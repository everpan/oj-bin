# 巨型文件/巨型函数拆分设计（第一轮 5 文件）

日期：2026-12-17 ｜ 分支：`refactor/megafile-split-1` ｜ 状态：已获批准方向，本文为实现依据

## 意图与动因

用户目标（按其原话）：**降低心智负担、减少冗余代码（DRY）、减少圈复杂度**。
不是追求"文件行数规约"，而是消灭读不懂的巨函数与职责混杂的巨文件。

仓库共有 51 个 >1000 行的代码文件，其中 21 个为测试文件（已是 `foo.rs`+`foo_tests.rs`
约定）、3 个不可拆（`shims/vendor_buffer.js` vendored、`bootstrap.js` 7-bit ASCII 红线、
`sample/global.d.ts` 纯类型）。真正目标是 26 个生产文件中负担最重的 5 个。

## 目标 / 非目标 / 反目标

**目标**
1. 拆分 5 个文件，保持全部 pub 接口与行为不变（纯提取/搬迁）。
2. 消灭被 `#[allow(clippy::too_many_lines)]` 压制的巨型函数；拆出的函数单一职责。
3. 每个拆出单元独立可测（INVEST）：自带场景用例（BDD，沿用仓库既有
   `scenario_name_in_snake_case` 命名约定，不引入新测试框架）。
4. 顺带 DRY：同文件内复制的 fixture/builder 合并；跨文件冗余登记不扩散。

**非目标**
- 不改任何行为、报错文案、公开 API；不加新功能。
- 不 bump 版本、不动 CHANGELOG（随下次发版列车）。
- 不拆 21 个测试大文件本身（除非其中 fixture 直接阻碍被拆文件）。
- 不动 mysql/postgres 插件间的跨 crate 胶水重复（登记为后续轮次候选）。
- 不引入复杂度统计工具；以 clippy 全绿 + 函数规模为验收。

**反目标（出现即失败）**
- 拆分后某场景用例由绿转红（行为漂移）。
- 为了"行数好看"制造无意义的透传层（反 INVEST）。
- 破坏下述红线。

## 约束（红线，来自 CLAUDE.md）

- 只用 release：`cargo build/test/clippy --release`，禁止 debug。
- 门禁三件：`cargo fmt --check`、`cargo clippy --release --workspace --all-targets -- -D warnings`、
  `cargo test --release`（按文件涉及范围可先 `-p` 收窄，收尾必须 workspace）。
- `bootstrap.js` 7-bit ASCII；`panic = "unwind"` 全插件保持；`JsRuntime` 是 `!Send`，
  池与持有点全部留在 `current_thread` 运行时。
- 两个 cargo test 不可并发；异步测试 `tokio::test(flavor = "current_thread")`。
- 拆分涉及 `src/bridge/mod.rs` 时，任何 `JsRuntime` 入口不得绕过 `patch_fs_loaded_sources`。

## 模块拆分形态（仓库既有约定）

沿用 `db_import.rs` 已示范的模式：`foo.rs` + `foo/` 子目录子模块，`foo.rs` 顶部
`pub use` 保持外部路径不变。测试文件保持仓库约定的同级 `*_tests.rs` + `#[path]` 声明，
跟随其主体模块移动声明位置；已存在的测试**原样保留**（搬迁声明≠改写用例）。

## 每文件拆分设计

执行顺序（我的裁量，按风险升序：先用机械搬迁验证模式，最后动最热核心）：

### ① src/bridge/db_import.rs（2241 → ~600 + 子文件）— 试点，机械搬迁
- `db_import/parse.rs` ← 现 `pub mod parse`（L352-882，~530 行）整块搬迁。
- `db_import/render.rs` ← 现 `pub mod render`（L891-1104）整块搬迁。
- `db_import.rs` 保留：ImportRegistry/ImportState/Finish/op_db_import。
- `op_db_import`（~270 行）拆为读取窗口 / 摄取 / finish 三段函数。
- 既有 4 个测试文件声明跟随，用例零改写；补 1-2 条钉住 op_db_import 分段行为的场景
  （若既有 op_tests 已覆盖则只登记）。

### ② plugins/oj-blob-s3/src/lib.rs（2189 → ~400 + 子文件）
- `ops_object.rs` ← impl 块一（L98-485）：put/append/multipart/range 读取。
- `ops_admin.rs` ← impl 块二（L663-1058）：list/remove/copy/versioning/upload_url。
- `versioning.rs` ← version_rows、parse_http_date_ms 等（若无独立必要则并入 ops_admin）。
- `lib.rs` 保留：插件入口、VTABLE、descriptor、init、BlobPluginState、S3Cfg、build_store、runtime。
- 场景用例：沿用既有 inline `#[cfg(test)]` 内容外移为 `*_tests.rs`；blob 能力面
  （v0.1.47 落地）已有用例的保持原样，缺口处补 given/when/then 场景（重点：versioning 行为）。

### ③ src/bridge/query.rs（2929 → ~200 + 子文件）
- `query/types.rs`：Op/Cond/CondTree/OrderBy/TableRef/Join/Verb/Agg*/Lit/Case/Win/ColSpec/
  QueryReq/IgnoreStrategy/QueryLimits + serde impls + check_alias + ignore_strategy。
- `query/cond.rs`：apply_op/escape_char_of/lit_expr/like_pred/col_ref/cond_expr*/leaf_subquery/validate_nested。
- `query/guard.rs`：registry/guard_req/guard_nested/reject_nested_*/normalize_limit/validate_truncate/validate_verb。
- `query/tenant.rs`：apply_tenant/tenant_value/apply_tenant_tree/apply_tenant_guard。
- `query/select.rs`：build_select_stmt（~340 行 → 按 clause 拆函数）/build_with_clause。
- `query/verb.rs`：build_statement/Exec impl/exec_route/op_db_query_build（~310 行 → 按 verb 分派拆）/op_db_query_sql/int_param/uint_param。
- `query/mod.rs`（原 query.rs）：re-export 维持 `query::*` 既有路径；共享小工具
  （to_qv/escape_like/build_sql/value_to_json/lookup）归 mod.rs。
- 测试：`query_tests.rs` 声明随 mod.rs 保留不动（集成用例钉住整体行为）；guard/tenant/verb
  若有行为缺口补少量聚焦场景。

### ④ oj/src/app.rs（3008 → ~300 + 子文件）
- `app/assemble.rs`：`assemble_backend`（L1317-2120，~800 行）拆装配阶段函数
  （kv/mq/schema+jwt+oidc+sso/mail+ldap/runtime mounts/cert/静态选项），每段 ≤~100 行。
- `app/worker_init.rs`：`App::from_config_as_worker`（L2165-2993，~830 行，"23 步装配"）
  按既有注释的步骤分组拆相位函数；`from_config` 保持薄派发。
- `app/legacy_view.rs`：warn_legacy_tail_wildcards/migration_warn_entries/legacy_entries/
  tail_entry_loses_coverage/view_*/is_legacy_prefix_shape/anon_view_of_route/split_segments。
- `app/gates.rs`：ownership_deny_of/sql_guard_of/migrate_gate_of/validate_route_timeouts/
  validate_mcp_gate/kv_is_distributed/rooms_cluster_gate/chrome_singleton。
- `app/mounts.rs`：static_opts_of/resolve_mounts/static_dir/scan_reserved_tool_names/
  validate_html_meta_handler/build_runtime_mounts。
- `app.rs`（mod 根）：App/ClientTransport/Capture 壳 + `pub use`。
- 删除该文件内的 `#[allow(clippy::too_many_lines)]` / 复核 `too_many_arguments`
  （装配相位用上下文 struct 收参，是否引入由实现期裁量，倾向引入）。
- 测试：`app_tests.rs`（1198 行）声明跟随；相位函数若有未钉行为补场景。

### ⑤ src/bridge/mod.rs（2382 → ~700 + 子文件）— 最后，最热
- `bridge/state.rs`：StableState/Extras/ReqState(+impl)/ModuleCtx/PerGenAssembly。
- `bridge/run_chain.rs`：`impl Bridge` 的 run_module/run_with/run* 链路（L1175-2204 的
  ~1029 行）按 checkout/req 重置/handler 执行/捕获/超时看门狗拆函数（多文件 `impl Bridge`
  块合法）。
- `bridge/sessions.rs`：TaskSession/WsSession/WsOutcome/RunError/start_inspector/driver_script。
- `mod.rs` 保留：模块声明、`bridge_ext` 定义、BRIDGE_ESM/BRIDGE_LAZY_ESM、op_finish/
  op_driver_error、Bridge 结构体与构造、Capture。
- 测试：`mod_tests.rs`（3215 行）声明不动，整体行为已重度钉住——这是敢拆它的底气；
  缺口行为不补新用例则必须在实现记录中说明为何安全。

## 裁决记录（2026-12-17，builder check 后定稿）

- **提交粒度（用户裁决）**：过程中**不提交**；5 文件全拆完、workspace 门禁全绿后一并汇报，
  由用户决定提交。中间干净点靠逐文件门禁纪律与按文件 diff 审阅保障。
- **② blob-s3 验证深度（用户裁决）**：启动本机 poc-minio 容器（既有测试实例，
  `OJ_TEST_S3` / `OJ_TEST_S3_VER` 注入，`oj-test-versions` 桶已开 versioning），拆分前、后
  各跑一次 env-gated 全腿，真实钉住 versioning 行为；跑完停容器。
- **DRY 与测试保留冲突（我的裁量）**：目标 4 的 DRY 合并**只作用于生产代码**；既有测试
  文件正文一律原样保留（声明可随模块搬迁，内容一字不改）。测试 fixture 冗余登记不扩散。
- **① 试点后的推进方式（我的裁量）**：① 三门禁全绿即继续 ②-⑤，不设人工检查点；
  模式与偏差记入实现记录，最终一并审阅。

## 每文件统一流程（BDD + INVEST）

1. **钉行为**：跑既有相关用例确认全绿基线（② 额外含 MinIO 全腿基线）；梳理该文件行为
   清单，缺口处先补场景用例（命名如 `import_csv_chunk_window_rejects_bad_row`，
   given/when/then 落在用例内注释或结构）。
2. **拆**：纯提取——函数/类型搬新文件，`pub use` 维持路径；不改一行逻辑；**测试正文
   一字不改**（生产代码内的复制粘贴 DRY 合并点逐点登记）。
3. **验**：`cargo fmt` → `cargo clippy --release --workspace --all-targets -- -D warnings`
   → `cargo test --release -p <涉及crate>`（② 追加 MinIO 全腿）；任何红灯：修复或回退，
   不带病前进。workspace 全量验证收尾一次。
4. **记**：每文件完成即更新本文的实现记录段（实际拆出的模块、DRY 合并点、遗留登记）。

## 实现记录

### ① db_import.rs（2026-12-17 完成，试点）
- 拆出：`db_import/parse.rs`（529 行）、`db_import/render.rs`（210 行）；主文件 2241 → 1562 行。
- `super::super` 父引用层级在新形态下不变，**use 前缀改动：零条**（比预期干净）。
- `op_db_import` 270 → ~64 行，拆相位：`validate_import_args` / `import_guards` /
  `import_pool_arm`（返回别名 `ImportArm`，应 clippy type_complexity）/
  `import_columns_quota` / `import_source_open`。
- `run_import` 292 → ~120 行：内嵌 `End` 枚举与 `exec_rows` 上提模块级，收口匹配块提取为
  `settle_finish`。spec 原写"op 拆三段"系笔误——三段（读取窗口/摄取/finish）实为 consumer
  分段，已按实拆（见台账 Ruling）。
- DRY 合并点：无（复制粘贴未出现）；`#[allow]` 变化：仅按相位删除了随迁注释，无 too_many_lines。
- 门禁：fmt ✓ / clippy workspace -D warnings ✓ / db_import 45 用例 = 基线 45 ✓。

### ② oj-blob-s3/lib.rs（2026-12-17 完成）
- 拆出：`ops_object.rs`（429，put/get/multipart 流式/sign）、`ops_admin.rs`（414，list/copy/
  metadata/url/versioning）；主文件 2189 → 587 行。VTABLE/extern 包装/descriptor/init 留 lib.rs。
- 测试三块外移：`lib_tests.rs`（211）/ `real_s3_capability_tests.rs`（473）/
  `real_s3_versions_tests.rs`（129），mod 名保持 → `crate::tests::*` 12 处引用零改动。
- 跨模块方法（cfg_of/do_*）提为 `pub(crate)`；导入按 cargo fix 收敛（cfg(test) 分裂脑导入
  手工回填，见台账）。
- 验证：本地腿 + **MinIO 真实全腿（OJ_TEST_S3 / OJ_TEST_S3_VER 双门禁）拆分前后各
  18/18 持平**，`real_versions_view` 真跑钉住 versioning 行为；容器已停。
- 门禁：fmt ✓ / workspace clippy -D warnings ✓ / 18 用例 = 基线 18 ✓。

### ③ query.rs（2026-12-17 完成）
- 拆出五子模块（`query/` 目录）：`types.rs`（677，数据模型+serde+limits）、`guards.rs`
  （429，registry/guard/嵌套拒绝/tenant 族）、`cond.rs`（598，条件表达式+to_qv）、
  `select.rs`（391，build_select_stmt+with 子句）、`verb.rs`（1001，validate_verb/build_statement/
  op_db_query_*）；根 `query.rs` 2929 → 23 行（mod 声明 + re-export，`query::*` 路径不变，
  `bridge::QueryLimits` 仍 pub）。
- 机制：签名行切块脚本 + 编译驱动收敛；`query_tests.rs`（3868 行）正文零改，仅补 use 行
  （原蹭根文件私有导入，见台账）。
- **遗留**：`build_select_stmt`（~340 行）与 `op_db_query_build`（~250 行）相位拆分未做——
  顺序管线变量穿线密集、被历史回归用例（v0.1.65/v0.1.81）钉死，留待专项批次逐段
  characterization；本文件无 too_many_lines 压制点。
- 门禁：fmt ✓ / workspace clippy -D warnings ✓ / query 138 用例 = 基线 138 ✓。

### ④ app.rs（2026-12-17 完成）
- 拆出：`app/assemble.rs`（1403，装配管线+各 build_* helper）、`app/worker_init.rs`（977）、
  `app/gates.rs`（189）、`app/legacy_view.rs`（154）、`app/mounts.rs`（280）；根 `app.rs`
  3008 → 175（App/Backend/ClientTransport/ResourceProfiles 等核心类型留根，pub 面显式
  `pub use` 保全——`oj::app::assemble_backend` 集成测试依赖已验）。
- `from_config_as_worker` 650 → ~190 行主流程 + 四相位：`run_migrate_and_seed` /
  `build_route_tables` / `register_input_contracts` / `build_http_router`；L36 死
  `#[allow(too_many_lines)]` 删除，app 域该压制点清零。
- **遗留**：`assemble_backend`（~800 行）与 `run_chain.rs` 的 `impl Bridge` 运行链路
  （含 ~190 行构造器 `with_dbs_and_loader`）相位拆分——同 ③ 裁决（顺序管线密集穿线，
  分别被 40 用例 / mod_tests 3215 行钉住），留专项批次
  （`from_config_as_worker` 已验证同款手法可行）。
- 门禁：fmt ✓ / workspace clippy -D warnings ✓ / oj app 40 用例 = 基线 40 ✓。

### ⑤ mod.rs（2026-12-17 完成）
- 拆出：`state.rs`（743，StableState/Extras/ReqState/ModuleCtx/PerGenAssembly/SqlGuard）、
  `run_chain.rs`（1054，`impl Bridge` 运行链路整体）、`sessions.rs`（177，driver_script/
  Ws*/TaskSession/RunError/start_inspector）；根 `mod.rs` 2382 → 478（模块声明 + use 区 +
  bridge_ext 装配 + Bridge 构造/Capture/ops）。
- 行为验证：only-js 全量 1351 passed（含 mod_tests 3215 行全套）；唯一红灯
  `raw_sql_op_exits_are_pinned` 系内容级守卫（include_str 扫描 op 注册名单），修订扫描面
  至四文件 + super:: 前缀归一，守卫意图不变（见 db_tests.rs 内注释登记）。
- 门禁：fmt ✓ / workspace clippy -D warnings ✓ / only-js 1351 ✓ / oj 全量 396+3+9 ✓。

## 留给实现者的裁量

- 相位函数的收参 struct（④④）是否引入、命名；子模块的最终命名与边界微调；
- `#[path]` 测试声明的具体落点；inline 测试外移的粒度；
- 拆分途中发现的第三处巨型函数（≤50 行余量）是否顺手拆（判断标准：拆后可读性明显提升
  且不扩测试面）。

## 专项批次实现记录（2026-12-17 第二轮：巨函数相位拆分 + DRY + 可见性收窄）

实施计划：`docs/superpowers/plans/2026-12-17-megafile-split-functions.md`。

- **③ query 巨函数清零**：
  - `select.rs`：`build_select_stmt` 339 → 21 行主流程 + 四相位 `resolve_select_ctx` /
    `apply_select_columns` / `apply_select_joins` / `apply_select_tail`（最大 172 行）。
  - `verb.rs`：`op_db_query_build` 315 → 52 行主流程 + 四相位 `prepare_query_build` /
    `exec_quota_and_timeout` / `execute_query_route` / `settle_query_quota`；
    `build_statement` 200 → 26 行按动词分派 + `build_insert_stmt` / `build_update_stmt` /
    `build_delete_stmt`。
  - 生产 DRY 合并点：三处重复的错误画像+结构化错误还原提取为 `trace_query_error`，
    两处 `Exec::Owned` 回滚提取为 `rollback_owned`。
  - 保留 `resolve_target` + `Exec` 绑定在 `op_db_query_build` 内（`Exec::Pool` 借用局部
    `target`，拆出函数需改 `ActiveTx` 为 `Arc<Mutex>`，裁决不动跨模块结构）。
- **④⑤ StableState 单一构造点 + assemble_backend 相位拆分**：
  - `state.rs`：`Extras` 派生 `Clone`；新增 `StableState::from_extras(dbs, kv, loader, registry, extras)`
    作为 Bridge 池与 `App::assemble_backend` 的唯一构造点。
  - `run_chain.rs`：`with_dbs_and_loader` 197 → 44 行（default 兜底 → `from_extras` →
    mail deliver → KillSwitch/RuntimePool）。
  - `assemble.rs`：`assemble_backend` 804 → ~130 行编排 + `AssembleScope` 收参 +
    四相位 `assemble_plugins_and_kv` / `assemble_data_plane` / `assemble_messaging` /
    `assemble_policy_registries`；DRY 合并点：原 260 行闭包影子绑定 + `Extras` 字面量 +
    手写 `StableState` 字面量收敛为单一 `extras` 累积（四相位边装配边写入，`work` 在
    `WorkerManager` 建成后回填，`make_bridge_of` 克隆模板并覆盖 `tasks_flag`/`work`）。
- **可见性收窄（deferred minor 闭环）**：
  - `query/*.rs` 内部项 `pub(crate)` → `pub(super)`（子模块直接 `use super::<sub>::*`）；
    仅 `escape_like`/`to_qv`/`lookup`/`build_sql`/`value_to_json`/`op_db_query_build`/
    `op_db_query_sql` 经 `query.rs` 精确 `pub(crate) use` 供 bridge 兄弟模块消费。
  - `app/*.rs` 内部项 `pub(crate)` → `pub(super)`；仅 `resolve_mounts` 保留 `pub(crate)`
    （`ResolvedMountKind::api` 为 `pub`，供 `serve_cmd` 经公开返回类型调用）。
  - 删除 `query.rs` / `app.rs` 全部 9 处 `#[allow(unused_imports)] pub(crate) use ...::*`；
    测试文件仅补子模块 `use` 行（`query_tests.rs` +1、`app_tests.rs` +1、
    `app_assembly_tests.rs` +1），正文断言零改动。
- **门禁**：fmt ✓ / workspace clippy `-D warnings` ✓ / workspace `cargo test --release`
  2451 passed 0 failed（`only-js` 1351、`query` 138、`oj` lib 396 + e2e 71 与基线逐条一致）。

## 验收清单

- [x] 5 文件全部完成，无 `#[allow(clippy::too_many_lines)]` 残留于这些文件
- [x] 三门禁全绿（fmt ✓ / clippy -D warnings ✓ / test --release workspace 2450 passed 0 failed）
- [x] 行为用例零转红（唯一红灯 raw_sql_op_exits_are_pinned 系内容级守卫，扫描面修订已登记）；新增场景用例 0（既有覆盖完整，缺口=0）
- [x] pub 路径不变（clippy workspace --all-targets 全绿即证；oj::app 5 项显式 pub use 保全）
- [x] 本文档实现记录五段落齐（①-⑤）
