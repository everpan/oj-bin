# 种子重放按 manifests.yaml 活跃版本锁过滤（2026-12-23）

## 问题与根因

远端站点多次升级 `wiz-pm` 后，自定义角色权限被无审计批量补回：17 个角色新增历史权限、项目经理从 41 项变回 75 项，新增项含当前 `sys_permission` 已不存在的 `.manage` 旧权限，同期无 `role.bindings.update` 审计；业务包移除快照恢复代码/数据并重启后仍复现。

根因在 oj 宿主冷启动种子重放（下游表名属 wiz-pm 库，非 oj 仓内 schema）：

- `oj/src/app/worker_init.rs:337-340`：`if !reused && worker_index == 0` 时逐 api 树调用 `seed::replay_all(stable.dbs.get(db_key), tdir, module_index)`，**丢弃了 `trees` 中的 `tts`（dev/release 标志）**。
- `oj/src/seed.rs:155-175`：`module_roots(dir, index)` 在 `index == None`（release 常规形态）时直接 `std::fs::read_dir(dir)` 收全部首层子目录并 `dirs.sort()`（字节字典序），**不读 `manifests.yaml`**；`index == Some` 时用裸 `if let Some(idx) = index` 而非 `manifest::covers(index, dir)`，多挂载下会跨树误用索引。
- `oj/src/seed.rs:443-466`：`replay_all` 按 `;` 切分后直接 `db.exec_with_params`，无运行期语句门禁（门禁 `checks::seed_stmt_allowed` 仅装在 `oj migrate --with-seed`，见 `oj/src/checks.rs:527`）。

因此 release 模式历史版本目录 `wiz-pm-0.6.55` 与活跃 `wiz-pm-0.6.283` 的种子都被重放，且 `0.6.55` 字典序排在 `0.6.283` 之后，旧权限 seed 在当前版本 seed 之后再次写回。`oj migrate`、路由聚合、fixtures、schema reconcile 均已走 `manifest::discover(dir, ts, index)`（`oj/src/migrate_cmd.rs:67`、`oj/src/migrate.rs:535,564`、`oj/src/app/worker_init.rs:346,384`），唯独 seed 重放是孤岛。

## 实现落地说明（2026-12-24 收尾订正）

评审期间方案里的 `release_route_lock_check` 在实现时已随此前提交的「活跃版本唯一真源」重构
并入 `oj/src/manifest.rs` 的 `pub fn active_modules(dir: &Path, allow_empty: bool)`，本设计里的
「提升 `release_route_lock_check` 为 `pub(crate)` 由 seed 与路由共引」**不再成立也不存在该函数**；
最终落地形态如下（以代码为准）：

- **单点锁判定**：`manifest::active_modules(dir, allow_empty)` 是 release 活跃模块（锁解析 +
  `validate_module` / `validate_version` + 活跃目录存在且非软链 + `manifest.yaml` 的
  name/version 与锁一致）的唯一真源；`allow_empty=true` 仅给热更复用路径（
  `worker_init.rs` 的 `build_route_tables` 传 `reused`），冷启动一律 `allow_empty=false`
  （空锁 → `release mode: <lock> missing or empty — run \`oj build\` first`）。
- **`discover` fail-closed**：`manifest::discover(dir, ts, index)` 的 release 分支走
  `active_modules(dir, false)`（不再允许空锁）；`oj migrate --with-seed` / `oj schema diff` /
  fixture / seed 重放共用这一道门，review 时发现的「`slim()` 放行空锁」已一并收紧。
- **seed 侧**：`replay_all` 的 `reused` 参数最终命名为 `allow_empty_lock`（语义同
  `active_modules` 的 `allow_empty`：仅热更复用路径为 `true`，冷启动恒 `false`，生产调用点
  `worker_init.rs` 的 `!reused && worker_index == 0` 内传 `false`），在 `default=None` 早退与
  方言门控之前先调 `active_modules(dir, false)?`；`module_roots(dir, ts, index, allow_empty_lock)`
  的 release 分支在 `allow_empty_lock=true` 时走 `active_modules(dir, true)`、否则走
  `manifest::discover(dir, false, index)`（`collect` 保留原签名 = `collect_with(.., false)`）；
  `replay_modules`（`oj migrate --with-seed`）吃 `slim()` 的 `discover` 结果，天然同源。
- **`-d/--module-root` 模式判定**：`serve_cmd::load_app_config` 的 `ts = !is_release(&dir)` 以
  覆盖后的 `dir` 自身判定（`is_release` = `dir/manifests.yaml` 是否存在），不看被覆盖前的
  config 主挂载——否则 `-d dist` 指向 release 产物树会被误判成 dev 树绕开锁门。
  `manifests.yaml` **整个文件缺失**的目录按此定义属 dev 树（不在 release 门禁范围）；
  空锁 `{}` / 坏锁 / 锁指向缺失或软链目录才是冷启动 fail-closed 的场景。
- **日志**：冷启动 `replay_all` 的 `seed ok` 带 `module/version/file（相对 dir）/dialect/stmts`；
  `oj migrate --with-seed` 的 `replay_modules` 只带 `module/file（文件名）/dialect/stmts`（JSON
  `seed.results[]` 同口径）。
- **`version_of` 在 dev 树的取值**：`version_of` 从 `<module>-<version>` 目录名解析；dev 树
  模块目录名就是 `<module>`（无 `-version` 后缀），解析为 `None`，日志 `version=` 输出空串 `""`。
- **`sqlstate_class` 共享表的 `0A` 超集**：取消 `jdbc errmap::redact` 与宿主
  `oj_plugin_ffi::strings::redact_text` 的合并（刻意差异：jdbc 要求 `@` 前含 `:`、终止符含
  `,<>()` 且不在 `/` 停）；`sqlstate_class` 的 `0A`（unsupported）对 mysql/pg 是行为超集
  （此前落 internal），已补插件侧单测与 `docs/devkit/plugins/oj-db-mysql.md` /
  `oj-db-postgres.md` 的类表述。

## 修复目标（验收对齐）

1. 冷启动 seed 重放只执行 `dist/api/manifests.yaml` 锁定的活跃版本目录中的 seed 文件；不扫描未列入活跃锁的历史版本目录。
2. release 模式 `manifests.yaml` 缺失/为空、或锁指向的活跃版本目录缺失 → fail-closed，不得回退为全目录扫描；启动进程非零退出（退出码 1，`oj/src/main.rs:28-34`）。
3. 仍遵守方言文件优先规则（`seed.<tag>.sql` 胜出、`seed.sql` 兜底，每活跃模块最多执行一个 seed 文件），顺序与迁移/路由同源、不依赖历史目录名字典序。
4. 日志明确记录实际执行的模块版本与 seed 文件（相对路径，不泄漏部署绝对路径），运维可逐条核对；日志须落盘（`logs/`，`serve/src/logging.rs:56,91-100`）而不只是 stderr。
5. `oj migrate --with-seed` 与 `oj serve` 的活跃版本解析规则一致（前者已同源，需回归钉死）。
6. 升级、重装、普通重启前后，不因 seed 重放造成角色定义/角色权限绑定/用户角色/数据范围变化（oj 侧仅保证不再重放非活跃版本 seed；handler、迁移 DDL、手工改库等属外部边界）。

## 实现方案

### A. 公共判据与活跃版本解析补齐

- **把 `release_route_lock_check` 提升为 `pub(crate)`**（`oj/src/app/assemble.rs:405` 现为 `pub(super)`，仅 `app` 子模块可见，`crate::seed` 不可达）。由 seed 与路由共同调用，保持"冷启动空锁拒绝、热更复用放行"的唯一真相；错误文案沿用 `"manifests.yaml missing or empty — run `oj build` first"`。
- **`manifest::discover` 的 release 分支（`oj/src/manifest.rs:253-265`）补白名单校验与目录身份复核**：
  - 对锁中的 `(m, v)` 调用 `validate_module` / `validate_version`（`src/bridge/module_scan.rs:61-83`，白名单 `[A-Za-z0-9_-]` / `[A-Za-z0-9._-]`；`build_cmd.rs:481` 生成的版本目录即取 `m.version`，合法产物必然通过，不误杀现存 `oj build` / `oj migrate` / `schema` 调用）。
  - `p.is_dir()` 后复核 `p.symlink_metadata()` 不为目录软链（或 `canonicalize(p) == p`），拒绝 `<m>-<v>` 是指向旧版本目录的符号链接——阻断部署侧以软链绕过活跃锁的路径。注意：`discover` 被多调用方共享，此处拒绝的是"同名活跃目录本身是软链"而非"树内任意软链"，符合部署 SOP「禁止活跃目录级软链」要求。
  - `load_lock` 的「缺失=空表」语义（`manifest.rs:154-161`）**不改**：`oj build` 首次构建（`build_cmd.rs:57,626`）、热更（`hot_reload.rs:507-530`）、`openapi_cmd.rs:86` 均依赖。
  - `index` 覆盖分支（`manifest.rs:233-239`）继续按 `covers()` 逐树判定，不动其语义。

### B. seed 收集统一走活跃版本解析

- `oj/src/seed.rs`：
  - **release（`!ts`）**：`module_roots(dir, ts, index)` 改走 `crate::manifest::discover(dir, ts, index)?`，得到 `Vec<(String, PathBuf)>`，仅含锁定的活跃版本目录（或 `covers()` 命中的索引模块）。`index` 判定用 `covers()`，删除裸 `if let Some(idx)` 与整树 `read_dir` 分支。
  - **dev（`ts=true`）**：**保留现有宽松首层子目录扫描**（`read_dir` + `dirs.sort()`），不调用 `discover` 的 `ts=true` 分支。理由：`discover` 的 dev 分支调 `load_modules(dir, Some("tasks"), None)`，要求每个首层目录有 `manifest.yaml` 且 `name == 目录名`（`manifest.rs:207-219,243`），而现有 12 个 seed 单测夹具仅写 `src/u/seed.sql`，全量切换会使它们全红；且 dev 树本无版本目录、无历史版本回弹风险。
  - `any_seed(dir, ts, index)` 与 `collect(dir, ts, index, dialect)` 同步改为接收 `ts` 并返回 `Result<_, String>`（仅 release 分支可能 Err）；`collect` 的 `skipped`/`misnamed` 告警逻辑不变。同步更新 `seed.rs` 中 7 处测试调用（`789, 843, 860, 882, 899, 901, 967`，新增参数 + `.unwrap()`）。
  - `replay_all(default, dir, ts, index, reused)`：
    1. **先做 release 空锁 fail-closed**（在 `default = None` 早退与方言门控之前，因为无 default 库的 release 站点同样会在 `build_route_tables` 因空锁失败，`worker_init.rs:390-398`）：`!ts && !reused` 时读 `load_lock(&dir.join("manifests.yaml"))`，为空或文件不存在 → 调用 `pub(crate) release_route_lock_check(&lock, reused)` 返回 Err 并点名 api 树路径。`reused` 作为纯门控参数保留（生产冷启动路径恒 `false`，单测可构造 `true` 钉死的合法热更分支）。纯静态站点 `trees` 为空（`worker_init.rs:105-114`），不进入本函数。
    2. `module_roots` 返回 Err（锁指向缺失活跃目录 / 非法模块名或版本 / 活跃目录为软链）直接 `?` 向上传播，不吞错、不回退全目录扫描。
    3. 成功日志用 `tracing::info!` 记录 `module`、`version`（从路径 `file_name()` 去掉 `{name}-` 前缀得到，或从锁反查）、`file`（**显式 `path.strip_prefix(dir)` 得到相对路径**——`show(p)` 只替换分隔符，对绝对路径仍输出完整部署路径，见 `seed.rs:283`）、`dialect`、`stmts`，落盘到 `logs/`；不额外加 `eprintln!` 双输出。启动期另打一条汇总 `eprintln!("oj: startup: seed replay {:?}")` 保留现有节拍日志（`worker_init.rs:341`）。
- `oj/src/app/worker_init.rs:337-340`：`for (tdir, tts) in trees` 传 `*tts` 与 `reused` 给 `replay_all`；`tts` 与路由/迁移同源。

### C. 保持不动的部分

- `seed::scan` / `seed::seed_candidates` / `seed::seed_dialect_of` / `pick` / `split_statements` / `translate_insert` / `create_tables`：`checks.rs:158,288,336` 的 S003/S006 构建期静态检查与 `--with-seed` 共用，**不改签名、不改语义**。
- 冷启动 `replay_all` 的 SQL 门禁不对称（`checks.rs:527-528`）：本次只收窄「哪些目录有资格提供 seed」，不改变 seed 内容信任边界（部署方自持工程，构建期已过 `oj check` S006）；不新增门禁开关。
- `oj migrate --with-seed`：`slim()` 已用 `manifest::discover`（`migrate_cmd.rs:67`），`--module <m>-<v>` 仅在已发现集合内筛选（`migrate_cmd.rs:68-94`），A 的校验与目录软链拒绝加完后自动与 `oj serve` 同源。

### D. 对抗性回归测试（覆盖验收条款）

在 `oj/src/seed.rs` 的 `#[cfg(test)]` 与必要 e2e 新增：

1. **历史版本不重放（正向/反向字典序）**：`manifests.yaml` 仅锁 `wiz-pm: 0.6.283`，活跃目录 `seed.sql` 写 `sentinel.active.seed`，历史目录 `wiz-pm-0.6.55` 与 `wiz-pm-0.5.8` 仅写 `sentinel.old.seed`；两种命名使历史目录字典序分别大于/小于活跃目录；`replay_all(Some(&db), &dist, false, None, false)` 后只查到活跃标记；重复执行 2 次不变量。
2. **旧权限写回击穿**：历史 seed 写 `INSERT OR REPLACE INTO sys_role_permission ...`（模拟旧 `.manage` 权限），活跃 seed 写当前权限；重启两次后角色权限表与首轮一致、旧权限不存在。
3. **fail-closed**：release 缺 `manifests.yaml` / 空锁 / 锁指向缺失活跃目录但存在历史目录 → 均 `Err` 且数据库零副作用；`reused=true` 空锁 → `Ok`。
4. **dev 树不受影响**：`ts=true` 无 `manifests.yaml` 仍按首层模块目录重放（保住既有单测与 dev 体验）。
5. **锁白名单与软链击穿**：`manifests.yaml` 含 `../` 模块名/版本 → `Err`；`<m>-<v>` 软链指向历史目录 → `Err`。
6. **方言优先 + `--with-seed` 同源**：活跃目录 `seed.sql` 与 `seed.sqlite.sql` 并存仅执行后者；同一 release 树跑 `oj migrate --with-seed` 结果只含活跃模块。

### E. 文档与版本同步

- `CHANGELOG.md` 新增条目（用户可见行为变更 + fail-closed 提示）。
- `docs/devkit/` 四件同步：`api-manual.md` §3 seed 章节与错误/限制表补「release 模式仅重放 manifests.yaml 活跃版本、缺锁/缺活跃目录 fail-closed（先 oj build）、热更不重放」；`SKILL.md` 陷阱速查；`scenarios.md` 升级/重装权限稳定性场景；`README.md` 索引。`cargo xtask build` 归置 `bin/devkit/` 并跑 `cargo test --release -p xtask`。
- 一律 `--release` 测试与 clippy；不在本机跑 Linux 全量构建。

## 部署 / 运维临时处置 SOP（修复上线前）

1. **停机**：`pgrep -f 'oj serve'` 确认服务进程；通过 systemd / K8s 停服，禁止在 worker 运行时移目录（ supervisor 会补员，见 `oj/src/supervisor/mod.rs:692-697`）。
2. **备份**：`dist/api/manifests.yaml`、版本目录清单（`ls -1 dist/api/wiz-pm-*`）、活跃版本目录全量（`manifest.yaml` + `seed*.sql` + `routes.js`）、`config.yaml`、以及数据库完整快照（seed 写库不可逆，权限回滚只能靠 DB 备份）。
3. **刷新锁与目录**：先 `oj build` 使 `manifests.yaml` 指向当前活跃版本且目录齐全（否则冷启动即在 `manifest::discover` / `release_route_lock_check` 失败，退出码 1）。
4. **移出历史**：将未列入 `manifests.yaml` 的 `wiz-pm-*` 目录移到 API 根之外的回滚区（保留活跃版本与回滚所需版本），或至少把历史目录的 `seed*.sql` 移出扫描路径；**不修改数据库、配置或正式角色权限**。
5. **校验锁与目录身份**：`manifests.yaml` 非空 map、每个 `<m>-<v>/manifest.yaml` 的 `name`/`version` 与锁一致（否则 `worker_init.rs:414-431` 拒启）、活跃目录不是指向旧版本的目录软链。
6. **升级 oj → 重启**，检查启动日志：逐条 `seed ok` 中的 `module` / `version` / `file`（相对路径）与 `module <name> v<v> — <desc>`（`worker_init.rs:432`）一一对应，条数等于 `manifests.yaml` 模块数，且无历史版本目录出现。
7. **只读权限核对**（表名属下游 wiz-pm 库，以实际下游 DDL 为准）：重启前后各导出一次 `sys_role`、`sys_role_permission`、`sys_user_role`、`sys_permission`、角色/权限数据范围表的行数与差集快照；断言差集为空、当前已不存在的旧 `.manage` 权限码不出现。热更（`reused=true`）与 `worker_index>0` 不重放 seed（`worker_init.rs:188-192,337-342`）。
8. **回滚**：还原移出的历史目录清单 + 还原旧 `manifests.yaml` 锁值 + 必要时换回旧 oj 二进制并重启；**数据库权限不会自动回退**，需单独用 DB 备份恢复。历史版本目录保留在 API 根外，避免再次被扫描。

## 四路评审处置记录（2026-12-23 第一轮：工程师 / 架构师 / 产品DX / 安全）

### 专家工程师（代码正确性）

- **采纳①**：`worker_init.rs:339` 丢弃 `tts` → `replay_all` 收 `ts`，逐树传 `*tts`。→ B。
- **采纳②**：`seed::module_roots` 用裸 `index.is_some()` 而非 `manifest::covers` → 改用 `discover` 的 release 分支后自动按树判定。→ B。
- **采纳③**：无条件 fail-closed 破坏热更复用（卸载全部模块）与 `app_assembly_tests.rs:145-149` → 仅在 `!reused` 判，复用 `release_route_lock_check`。→ A/B。
- **采纳④**：`checks.rs` / S006 用 `seed::scan` 独立扫源树，`seed::scan` 不改签名。→ C。
- **采纳⑤**：现有单测签名与 `Result` 断言需同步。→ B。

### 架构师（分层与长期演进）

- **采纳**：`discover` 已是 migrate/verify/reconcile/assemble/fixtures/routes 的共同解析入口，复用、不新增抽象或开关。→ B/C。
- **采纳**：`load_lock` 缺失=空表是首次构建与热更的合法语义，fail-closed 放调用层。→ A/B。
- **采纳**：`build_schema_and_modules` 保证跨挂载模块名全局唯一，`module_index` 仅覆盖单树 → `covers()` 逐树判定。→ B。

### 产品 / DX

- **采纳①**：仅 release 树按锁过滤，dev 树维持首层扫描，避免升级打断 dev 用户与纯静态站。→ B。
- **采纳②**：错误文案复用「run `oj build` first」，日志给出版本维度。→ A/B。
- **采纳③**：不加运维绕过开关；文档同步 `docs/devkit/` 四件 + `CHANGELOG.md`。→ C/E。
- **部分采纳④**：「权限数据不变」在 oj 侧仅保证不再重放非活跃版本 seed。→ 目标 6。

### 安全工程师（红线与不可信输入）

- **采纳①**：`manifest::discover` release 分支未校验 `(m, v)` 即 `dir.join` → 下沉 `validate_module`/`validate_version` + 目录身份复核。→ A。
- **采纳②**：`load_lock` 缺失=空表与多重早退导致 fail-closed 不闭合 → `replay_all` 独立显式门禁。→ B。
- **不采纳（改冷启动 SQL 门禁）**：`checks.rs:527-528` 明确冷启动不加 `seed_stmt_allowed` 是有意信任边界；本次缺陷是「目录集合错」而非「SQL 内容错」，加门禁改变既有自持工程语义并扩大范围。→ C。
- **采纳③**：日志只输出相对路径、不打印 SQL 全文。→ B/C。
- **软链遗留**：第一轮暂不拒绝目录级软链；由第二轮部署评审升级为阻断，见 A 与 SOP。

## 四路评审处置记录（2026-12-23 第二轮：架构师 / 工程师 / 部署 / 运维）

### 架构师（分层与可见性）

- **阻断采纳**：`release_route_lock_check` 是 `pub(super)`（`assemble.rs:405`），`crate::seed` 不可达；提升为 `pub(crate)` 由 seed 与路由共引，不复制第二份判据；`load_lock` 缺失=空表需与 `worker_init.rs:390` 口径对齐。→ A/B。
- **重要采纳**：`validate_module`/`validate_version` 白名单与 `build_cmd.rs:481` 产物一致，不误杀；但 canonicalize「仅在 dir 内」与"不拒绝软链"冲突 → 收紧为拒绝活跃目录本身是符号链接。→ A。
- **重要采纳**：`reused` 在生产冷启动路径恒 `false`，明确定位为纯门控参数（单测构造 `true` 验证热更合法分支）。→ B。
- **建议采纳**：纯静态站点 `trees` 为空才不进 `replay_all`，补前置说明。→ B。

### 专家工程师（实现可行性）

- **阻断采纳**：`discover` 的 `ts=true` 分支强制 `load_modules`（要求 `manifest.yaml` 且 `name == 目录名`，`manifest.rs:207-219,243`），而现有 12 个 seed 单测夹具无 `manifest.yaml`，全切会全红；D4 还混淆了 `manifests.yaml`（锁）与 `manifest.yaml`（模块清单） → dev 树保留宽松首层扫描，仅 release 走 `discover`。→ B/D4。
- **重要采纳**：签名扩散实际是 `seed.rs:789, 843, 860, 882, 899, 901, 967` 共 7 处（新增参数 + `.unwrap()`），修正第一轮"12 处"表述。→ B。
- **重要采纳**：`default=None` 早退之前判 release 空锁合理（无 default 库的 release 站点同样在 `worker_init.rs:390-398` 失败）。→ B。
- **建议采纳**：`show(p)` 不保证相对路径（仅替换分隔符），必须显式 `strip_prefix(dir)`；`version` 从目录名 `{name}-` 后缀或锁反查。→ B。

### 部署工程师

- **阻断采纳**：升级顺序缺 `oj build` 前置，且 seed 在 `build_route_tables` 之前执行（`worker_init.rs:337` vs `374`）→ SOP 改为「停机 → `oj build` 刷新锁 → 移出历史 → 升级 oj → 重启」，注明维护窗口。→ SOP 1-6。
- **阻断采纳**：软链是真实风险，活跃目录 `<m>-<v>` 不得是软链，须 `symlink_metadata` 拒绝并在 SOP 明令禁止。→ A / SOP 5。
- **重要采纳**：多 api / 混合 / supervisor / `OJ_SUPERVISOR=off` 下 `!reused && worker_index == 0` 保证只跑一次；但任一 release 树缺锁即整站失败。→ B / SOP。
- **重要采纳**：补备份清单与回滚章节（还原锁 + 旧 oj，DB 权限需单独恢复）。→ SOP 2, 8。
- **建议采纳**：日志只保留结构化 `tracing::info!`，不双写 `eprintln!`。→ B。
- **不采纳（版本 `+build` 误杀担心）**：`validate_version` 白名单 `[A-Za-z0-9._-]` 不含 `+`，而 `build_cmd.rs:481` 用 `m.version` 生成目录，`manifest.rs:374-382` 已有相应测试约束；如有新版本格式需求属独立变更。→ A。

### 运维工程师

- **阻断采纳**：`sys_role_permission` 等表在 oj 仓内无对应 schema（属下游 wiz-pm 库），核对口径必须注明"以实际下游 DDL 为准"；补「停机确认」落地判据（`pgrep -f 'oj serve'` + supervisor 补员风险 `supervisor/mod.rs:692-697`）。→ SOP 1, 7。
- **重要采纳**：日志须落盘 `logs/`（`serve/src/logging.rs:56,91-100`）并给出「逐条 `seed ok` 与 `module <name> v<v>` 一一对应、条数等于锁模块数」的验收口径，退出码 1 与 `oj build` 提示。→ 目标 2, 4 / SOP 6。
- **重要采纳**：补回滚动作与"权限不自动回退"说明。→ SOP 8。
- **建议采纳**：校验 `manifests.yaml` 含 `manifest.yaml` 的 `name`/`version` 一致性、无目录级软链，以及升级前后快照差集断言。→ SOP 5, 7。
