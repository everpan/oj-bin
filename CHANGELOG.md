# CHANGELOG

以 `oj/Cargo.toml` 的 version 递增提交作为版本分界（该提交即本版本的发布点），fix 类改动在每个版本内单列一组。

**版本分界提交的固定动作**（发版自查）：
1. 递增 `oj/Cargo.toml` 的 version（`Cargo.lock` 中该包条目同步）；
2. 本节标题由「下一版（未发布）」改为具体版本号（未打标签时注明）；
3. **同步更新对外文档 `docs/devkit/` 四件**——`api-manual.md` / `scenarios.md` / `SKILL.md` /
   `README.md` 必须与该版**用户可见变更**逐条对齐（新 API 与报错文案进 `api-manual.md` 的对应
   章节**及错误/限制表**，高频陷阱进 `SKILL.md` 陷阱速查，可照抄场景进 `scenarios.md`）；
4. `cargo xtask build` 归置 `bin/devkit/`（`cargo test --release -p xtask` 的 devkit 契约用例
   校验产物与源文件一致）；
5. 发布点打标签（annotated：`git tag -a vX.Y.Z -m "<version>: <一句话摘要>"`）并
   `git push origin vX.Y.Z`。**若暂不打标签，必须在本节标题或引言里写明「未打标签」**——
   文档的标签状态要与实际的 `git tag` 一致，不能一处说未打、另一处已存在。

详见 `docs/devkit/README.md`「版本同步要求」。

## v0.2.10

- **修复：dev `--module-root` 启动种子重放漏执行（0.2.9 回归）**：0.2.9 给 `seed::module_roots`
  引入 release/dev 分流时，dev（`ts`）分支改为硬扫挂载目录首层子目录且丢弃 `ModuleIndex`，
  导致 `--module-root src`（尤其模块根不在首层的聚合布局 `src/app/api/<mod>`）下 `oj serve`
  找不到任何 `seed.sql`、静默跳过种子重放——全新 dev 库迁移后 `users` 为空、登录恒 401。
  现 dev 分支在 `manifest::covers(index, dir)` 命中本树时恢复按索引返回模块根（与 0.2.3 一致），
  未覆盖的其他挂载树仍走首层扫描互不污染；release（`!ts`）锁语义不变。回归测试
  `dev_module_root_index_used_for_nested_seed` / `dev_module_root_index_does_not_cross_trees` 钉死。

## v0.2.9

- **修复：release 冷启动 seed 重放只执行 `manifests.yaml` 活跃版本，历史版本目录不再重放**：
  此前 `seed::replay_all` 直接扫 API 根目录全部首层子目录并按目录名字典序重放 `seed*.sql`，
  未按 `dist/api/manifests.yaml` 锁过滤；历史版本目录（如 `wiz-pm-0.6.55` 字典序排在
  `wiz-pm-0.6.283` 之后）的旧种子会在每次启动/升级后把旧角色权限无审计写回。现改为：
  release 树复用 `manifest::discover` 只重放锁定的活跃版本目录（dev 树维持首层宽松扫描），
  `manifest::discover` 补齐锁键/版本白名单校验与拒绝活跃目录级软链；release 冷启动缺
  `manifests.yaml` / 空锁 / 锁指向缺失目录时 **fail-closed**（`manifests.yaml missing or
  empty — run `oj build` first`，退出码 1），绝不回退扫描历史版本；热更复用路径空锁仍放行。
  成功日志 `seed ok` 增 `version=` 与相对 `file=`，便于核对实际执行的活跃版本。
  `oj migrate --with-seed` 同源（已走 `discover`）。`docs/devkit/` 四件已同步。
  - 补齐 `manifest::discover` 的 release 分支为 fail-closed（空锁 / 坏锁 / 锁指向缺失或软链
    目录一律 `Err`，此前 migrate/fixture/schema diff 走 `allow_empty=true` 会放行空锁）；
    `oj migrate --with-seed` / `oj schema diff` 冷启动同样在迁移前报错且数据库零副作用。
  - `-d/--module-root` 覆盖目录时 mode 判定（`ts = !is_release(&dir)`）改以覆盖后的 `dir`
    自身为准（此前看 config 主挂载，`-d dist` 指向缺锁产物树会被误判为 dev 树绕开锁门）；
    `manifests.yaml` 整个文件缺失的目录仍按 dev 树处理。
  - `sqlstate_class` 下沉共享到 `oj_plugin_ffi::strings`（mysql / postgres / jdbc 三插件共用），
    `0A`（unsupported）对 mysql/pg 为行为超集（此前落 internal），已补插件单测与
    `docs/devkit/plugins/` 类表述；jdbc `errmap::redact` 与宿主 `redact_text` 的差异
    （要求 `:` 前有凭据形态、终止符含 `,<>()` 且不在 `/` 停）属刻意保留，注释已说明。
- **修复：`bootstrap.js` 漏导入 4 个已注册 op，导致 `ws.broadcast(room, 二进制)` 与
  `ws.roomStateSet/Get/Del` 运行期抛 `ReferenceError`**：`op_ws_broadcast_bin` /
  `op_ws_room_state_set` / `op_ws_room_state_get` / `op_ws_room_state_del` 已在 Rust
  侧注册并在 `ws.*` 包装中调用，但未列入 `ext:core/ops` 的 import 块。现补齐导入，并加
  `bootstrap_js_imports_every_op_it_calls` 静态守卫与 `ws_gateway_tests` 全链回归钉死。
- **修复：MySQL 下 `db_seq::next_seq_value`（`job_lease` fencing token 取号）必报
  `db.nextSeq: no value returned`**：`seq_next` 内部已 `pick_v` 解包出 `v` 字段值，MySQL 分支
  又把它包成单元素数组二次 `pick_v`，对数值 `.get("v")` 恒为 None，导致 MySQL 上任务租约
  fencing token 分配恒失败。现 MySQL 分支直接使用已解包值，补 `db_seq_gateway_tests` 三方言回归。

## v0.2.8

- **修复/增强：supervisor 形态装/卸/升级模块免手动重启（force 恒物理换代 + manifests 锁 diff）**：
  manifests 锁 diff 并入 supervisor `apply_patch` 换代判定——装模块（只改 `dist/manifests.yaml`
  与版本目录、config 未动）后 `POST {base}/_system/config?force=1`（或特权 JS
  `server.reloadConfig(true)`）即触发 **N+1 滚动换代**（新 worker 继承监听 socket → Ready →
  排空旧 worker，零停机，调用方槽先答完本次响应再排空），响应 `applied` 含 `±name@ver`
  （升级 = `-旧@v`+`+新@v` 成对）；**非 force reload 同样因锁变判 changed**（v0.2.7 及此前
  supervisor 形态锁 diff 缺席、装模块误报 `unchanged`、`applied` 恒空须手动重启——已修复）。
  **`?force=1` 语义统一为「恒物理换代」**：YAML supervisor 模式此前 force 零变更只推代际号
  不换代——现与 DSN/单进程形态对齐，force 即「重启业务子进程」接口。失败两腿：锁解析失败
  = 预检 **400** 不换代；模块树不完整 = 换代后装配失败 3 次重试 → **整代回滚 500**、旧代码
  续服务。调用方契约：文件全部落盘后再调 reload。
- **限制（登记）**：URL api 挂载不进 manifests 锁快照（resolve 须整包下载/re-hash，不得进
  换代临界区；URL 重发布且 doc 未变不自动检测，需显式 force）；dev(TS) 挂载不进锁快照
  （per-request mtime 即时生效）；supervisor 形态 `GET _system/config` 无单进程形态的
  `modules` 键（worker/代际看 `workers[]`）。**同版本号重建不产生锁 diff**（改代码不升
  版本 → 非 force 判 unchanged，需升版本或显式 force）；**崩溃补员不刷新换代基线**——
  补员带来的新模块会在下一次非 force reload 重复报一次 `±name@ver` 并多滚一代（无害自愈）。
  staged CAS 段随 reload/force 连带提交（既有契约，显性化）。`docs/devkit/` 四件已同步
  （api-manual 错误/限制表 + SKILL 陷阱速查 + scenarios 场景 35 + README 索引）。


## v0.2.7

- **新增：第一方表格引擎插件 `oj-xlsx-sheet` 与 `xlsx-sidecar` 迁入上游统一管理**：
  `xlsx-sidecar`（19 op 同步内联引擎，`single-thread`）与适配层 `plugins/oj-xlsx-sheet`
  纳入 workspace 与 `cargo xtask build` 第一方插件清单；inline `open` 内联上限 64 MiB
  （其余 op 256 KiB），暂存目录 `sheet-stage-<pid>-*` 由 `sheet.close` / 打开失败 /
  1h 孤儿清扫回收。
- **新增：`chrome.screenshot(opts?)` 与 `chrome.setViewport(opts?)` 原语**：
  分别原样透传 CDP `Page.captureScreenshot`（resolve PNG/JPEG `Uint8Array`，复用
  256 MiB 体积闸与 60s 超时）与 `Emulation.setDeviceMetricsOverride`（resolve
  `undefined`）；`sample/global.d.ts` 与 `docs/devkit/` 四件同步补齐。
- **修复：`xlsx-sidecar` 非 ASCII hex 颜色字节切片 panic**：
  `visuals/colors.rs`（`parse_hex_rgb` / `resolve_color` / `read_indexed_palette`）与
  `sparklines.rs`（`argb_to_hex`）原仅凭字节长度 8/6 切片 `&s[2..]` / `&s[0..2]`，
  恶意构造工作簿在字节 2 落在多字节 UTF-8 字符内部（如 `val="aébcdef"`）时触发
  panic；现经 `is_ascii()` / `str::get(2..)` 安全拒绝，并补单元回归用例。

## v0.2.6

- **修复：daemon / worker re-exec 双闸门补严（空 `OJ_BUNDLED_LD=` 与残留路径误伤）**：
  `daemon_reexec_cmd` 原仅凭 `OJ_BUNDLED_LD` 存在即进打包分支——外部 profile 设空
  `OJ_BUNDLED_LD=` 会让非打包部署的 `oj serve --daemon` 误报 `bundled-form layout broken`
  退出；supervisor worker spawn 复用该路径时未校验当前进程映像，shell 残留旧打包路径
  `OJ_BUNDLED_LD` 可能劫持普通二进制的 worker 启动。现统一收敛到 `bundled_reexec_cmd`
  双闸门：非空 `OJ_BUNDLED_LD` **且** `current_exe()` 为加载器映像（复用
  `only_js::bridge::exec::is_loader_image`）才走随包 ld-linux 重执行，其余一律直通
  当前可执行文件；打包分支改为注入映像路径的纯函数回归用例。
- **重构：五大巨型文件与四大巨型函数拆分降圈复杂度（无用户可见 API 变更）**：
  `db_import` / `query` / `app` / `mod` / `oj-blob-s3` 五文件拆分子模块；
  `build_select_stmt`、`op_db_query_build`、`build_statement`、`with_dbs_and_loader`、
  `assemble_backend` 按相位拆分；新增 `StableState::from_extras` 作为 Bridge 池与
  `App::assemble_backend` 唯一构造点（根 `StableState` 与 Bridge 一致补齐 `default`
  库兜底并移除调用侧重复检查）；`query/` 与 `app/` 内部项可见性收窄为 `pub(super)`。
  全量 workspace release 2452 用例 0 失败。

## v0.2.5

- **修复：glibc 打包形态 supervisor/worker 子进程 spawn 丢双闸门（0.2.104→0.2.205 部署
  升级实测 P0，OJ-10 同类回归）**：打包形态下进程映像是随包 ld-linux，worker spawn 路径
  直接 `Command::new(current_exe())` + serve 参数 → `ld-linux serve -c …` 把子命令当共享
  对象，`oj serve` 报 `slot 0 exited before Ready`（前台与 `--daemon` 皆失败；DSN 模式
  无 `OJ_SUPERVISOR=off` 逃生口，站点完全起不来）。修复：`spawn_worker` 复用 daemon
  re-exec 的同一套解析（`worker_reexec_cmd`：随包 `ld-linux --library-path <bin>/lib
  <bin>/oj.bin` 前缀 + serve 参数；非打包形态 env 缺省原样 current_exe 直通，行为不变）。
  布局异常（有 `OJ_BUNDLED_LD` 但 oj.bin 与启动器都不在）→ fail-fast 点名「bundled-form
  layout broken」，不再静默回落 current_exe 死得不明不白。回归测试覆盖 YAML 与 DSN 两
  种配置模式的 worker argv 双闸门前缀（真实 glibc 打包布局腿由发布管线覆盖）。

## v0.2.4

- **`platform` 段转表管理（用户裁定 2026-12-16：web 表单可增加与修改；LOCAL_ONLY 写门禁
  对其解除）**：自 `LOCAL_ONLY_SECTIONS` 移出、加入 `WRITABLE_SECTIONS`——superadmin 可经
  `PUT {base}/_system/config`（整段替换/暂存/reload 全套既有机制）在线维护特权面拓扑
  （modules/root/trusted_paths/exec），坏段 reload 仍由装配期形状校验 3 连败自动回滚兜底
  （fail-safe 不变）。非 superadmin 的 GET doc 摘除 platform 段（与 workers/leader_status
  同一元数据读门禁）。**升级兜底**：upgrade 前导入的表无 platform（旧版 LOCAL_ONLY 剥除），
  supervisor 启动期检测「表缺段且本机 config.yaml 有」即自播种基线
  （`seed_section_if_absent`，表值优先绝不覆盖），特权面不随升级静默失效。
  首次引导语义不变（空表 import 本就含 platform，不再剥除）。
  **同版修复（自 v0.2.2 起问题清单，2026-12-16）**：
  - `platform` 写白名单单测同步（测试原仍把 platform 当禁改段，改列白名单并补
    `--config` 自身段拒写断言）。
  - POST 触发 / JS `server.reloadConfig` 改经与 `ConfigOp::Apply` 同一路径，补上
    `reload` 审计落痕（此前直调 `apply_patch` 绕过审计，`reload` action 成死代码）。
  - rollback 回写 DSN 表不再吞 `stage_sections` 错误：先清 pending、写表失败显式
    报错不落审计不换代；`previous_doc` 轮转支持连续往返；在途 staged rollout 下
    rollback 成功（表/内存一致）。
  - 非 superadmin GET 同时摘除 `pending.platform`（此前只摘 `doc.platform`）。
  - `new_audit_id` 的 pid/seq 定宽零填充，字典序恒等于时间序（跨位数不再乱序）。
  - supervisor 启动期 platform 播种失败只打 error 日志、不再把表里不存在的段塞进
    运行时 doc（避免内存/表分叉）。
  - `apply_patch` 纯 force 触发（空 patch 且无在途暂存）不再空开 CAS rollout 账
    （此前 `stage_sections` 产空 rollout → `commit_rollout` 查无行报 500，POST 触发
    恢复可用）。
  - `plugins/oj-auth` 升 0.1.2（v0.2.2 `Claims.roles: #[serde(default)]` 后补版本）。
  - `scripts/local-release.sh` 补 L2 jdbc 桥 jar 构建段（宿主持有 gradlew shadowJar，
    三腿复用）；devkit 文档中 `platform` 契约/读门禁/审计文案与 `CHANGELOG` 矛盾句同步
    纠正。

## v0.2.3

**特性：`_system/config` 服务端审计、元数据读门禁与 DSN 回显打码（来自 oj-module 上游
需求提案「配置审计持久化、DSN 凭据脱敏与读门禁」）**：

- **服务端审计流水（需求一闭环）**：DSN 模式全部写动词（PUT/DELETE/`?wait=0` 暂存/
  revert/rollback/POST 触发）成功后由 supervisor 落 `_oj_config_audit` 表一行——
  `actor`（`<verb>:<JWT sub>`，回环豁免记 `loopback`）、`action`（put/delete/stage/
  revert/rollback/reload/import）、段清单、`generation`、sha256 前后（与 GET 同口径的
  脱敏 sha）、`patch`（落库前过统一脱敏——审计表不存明文密钥）。查询端点
  `GET {base}/_system/config/audit?limit=N`（superadmin，行新→旧，limit 夹取 1..=1000）。
  CLI（`oj config init` 导入）同样落 `import` 行；`oj config export` 只读不记。**SQL
  直写 `_oj_config` 无法审计**（绕开 oj 的路径，登记为已知限制）。页面侧
  `system/config-audit` 自此为老站点兼容层。落痕 best-effort：审计写失败不回滚已生效
  配置（避免响应与实际状态分叉），打 error 日志。
- **元数据读门禁（需求三闭环）**：`GET {base}/_system/config` 的 `workers[]`（含 pid）/
  `leader_status` 仅 `superadmin` 可见，普通认证用户**字段省略**（BDD 允许 403 或省略；
  省略保住页面非 superadmin 只读视图）——`doc`（已脱敏）/`pending`/`sha256`/`generation`
  保持可见。审计查询同走 superadmin 门禁。
- **`config_path` 回显打码（需求二残留缺口）**：需求文档描述的「GET doc 明文 DSN」经
  复核为已闭环（v0.2.0 起三层脱敏 + sha 按脱敏后 doc 计算，e2e 已断言）；但深挖发现
  `ReloadMeta.config_path` 曾直接存原始 `-c` 参数——DSN 模式下即完整
  `mysql://user:pass@host/db`，而 `GET {base}/_system/health`（**匿名可访问**，为监控
  轮询设计）与 GET 摘要都会回显该字段。现构造期过 `redact_dsn_shape` 打码为
  `scheme://user:******@host/…`（worker 与单进程两处调用点同改；YAML 路径原样）。
- 写门禁取操作者：`gate_superadmin` 由「验完即弃」改为返回 JWT `sub`（oj-auth 输出形
  `{"id","roles",…}`，`id` 即 sub 映射；生态守卫透传 payload 时认 `sub`）——actor 落痕
  与门禁同源一次验签。
- **大文件拆分重构**（同版内聚）：`serve/src/reload.rs`（1312 行）拆出 `config_api.rs`
  （`_system/config` HTTP 面）；`oj/src/supervisor/mod.rs` 拆出 `config_ops.rs`
  （ConfigOp 分发 + 审计落痕）、`rollout.rs`（滚动换代 + apply_patch）、`tests.rs`；
  `oj/src/serve_cmd.rs`（2411 行）目录化拆出 `daemon.rs` / `plugins.rs` / `ojinfo.rs` /
  `hot_reload.rs`。全部纯搬移 + `pub(crate)`/re-export，对外路径（`serve::reload::ConfigOp`、
  `serve_cmd::*`）不变，既有测试文件经显式 `use super::<子模块>` 对位。
- CI 修复：`serve_cmd_tests.rs` 对 daemon 子模块的四项 `#[cfg(unix)]` 导入补齐同款门控
  （`strip_daemon_flag` 平台无关保持无条件导入）——拆分重构后 Windows 的 lib test 编译
  E0432（`cargo test --workspace` 首次在 Windows CI 实锤）。
- 本地三平台发行流水线（spec：docs/2026-12-16-local-release-design.md，起因：CI 三腿
  2026-12-15 两条栽在 hosted runner 基建）：`scripts/local-release.sh` 一条命令完成
  mac 原生 / linux-gnu（Apple container amd64 + Rosetta 内原生，glibc 2.31 基线全同构）/
  windows-msvc（cargo-xwin 交叉）三腿构建→打包→smoke→npm 发布，分步缓存
  （L0 工具链镜像/L1 registry/L2 jar/L3 按 rustc+lock 的 per-triple 编译缓存/L4 打包/L5
  发布幂等）。配套改动：xtask 增 `--target`/`OJ_CARGO_WRAPPER`/`CARGO_TARGET_DIR` 感知
  （产物命名按 target triple 推导，交叉时跳过 plugins.lock）；deploy.sh 增
  `OJ_RELEASE_TRIPLE`/`OJ_SKIP_SMOKE`（windows 交叉产 zip，未覆盖时行为逐字节不变）；
  npm-publish.sh 鉴权双模式（OIDC 环境在 = CI 严格 OIDC-only 逐字节不变，本地 =
  npm whoami 预检直发）。

e2e：`config_api_e2e` 新增 BDD 用例（写后流水可查 actor/generation/脱敏 patch/sha 对账、
stage/revert 留痕、非 superadmin 审计 403、GET 元数据省略）；`config_policy` 补
`config_display_path` 打码单测；`config_store` 补审计表读写单测；`config_cmd` 补 CLI
导入落痕断言。doc 四件（api-manual CRUD 表与限制表 / SKILL 陷阱 / scenarios 场景 95）
已对齐。

## v0.2.2

**修复：supervisor 空闲自退（U11，来自 oj-module 上游需求提案）**：

- 修复 `oj serve`（supervisor 模式，默认开启）**空闲 2 秒即静默优雅停机**的致命缺陷：
  主循环 2s tick 兜底臂曾用 `try_recv().ok()` 把「事件通道开着但空」（`Empty`，空闲）
  抹成 `None`，与「通道真关闭」（`Disconnected`）混同 → 命中 `None => break` → 停机
  退出 0。现区分二者：`Empty` 喂 `SupEvent::Tick` 空闲心跳继续循环，仅 `Disconnected`
  保持既有退出语义；YAML 与 DSN 两形态起站静置回归用例覆盖（`supervisor_unix.rs` /
  `config_api_e2e.rs`），另有 tick 臂源码门禁单测防复发。
- 停机可观测：主循环任何退出分支（SIGINT/SIGTERM/通道关闭/补员放弃）均在 stderr
  打一行原因（`oj: supervisor exiting: …`），不再静默。
- `_system/config` 写门禁 403 文案带自诊线索（契约显性化）：`role superadmin required
  (token payload roles=[…], expected ["superadmin"] in JWT payload; sign via jwt.sign roles)`
  ——按「roles 走 DB」口径签发的生态方恒 403 时可一眼定位；devkit 手册补「写门禁按
  JWT payload 顶层 roles 判 superadmin」契约行（api-manual CRUD 节 + 限制表 +
  scenarios 场景 95 + SKILL 陷阱速查）。门禁语义不放宽（运维铸签入口为押后项）。
  **行为修正**：守卫侧（oj-auth 与 core crypto 同形）`roles` 缺省 `[]`——生态方用
  第三方 JWT 库签发、payload **缺** `roles` 键的 token 从误导性 401 改为 403 + 自诊
  文案（与 `roles:[]` 同口径；`[]` 仍非 superadmin，安全面不变）。
- 补员重试穷尽退出前执行 `shutdown_all` 清场——此前带着仍持共享监听口的存活 worker
  退出，systemd/auto-restart 下一次起站 bind 失败 → 重启循环；任何停机分支均有
  原因行（`oj: supervisor exiting: …`）。
- **`_system/config` 普通 POST 触发收紧进 superadmin 门禁（行为变更）**：POST（空 body
  触发 / `?force=1` / `?revert` / `?rollback`）此前仅要求验签——普通认证用户可在
  superadmin `?wait=0` 暂存后 POST 使其生效，或 `?force=1` 强制全员换代。现触发与写入
  同权（PUT/DELETE/POST 全部 superadmin；`auth:` 未配仍回环豁免，JS
  `server.reloadConfig` 的 platform 特权面不变）。**以非 superadmin 服务令牌 POST
  触发热更的调度器需给令牌补 `roles:["superadmin"]`**。
- supervisor 主循环清理：删除 2s tick 兜底臂与全仓无 push 点的 `pending_exits` 死代码
  ——空闲即阻塞在 `recv()`（保活语义不变，U11 回归由空闲 e2e 用例守护）；
  `config_api_e2e` 零丢失探针记录失败原因（状态码 vs 传输错误）便于偶发归因。

## v0.2.1

**测试与 CI 稳定性修复（无用户可见 API 变更）**：

- 修复 Windows supervisor 集成测试（`supervisor_windows.rs`）在高负载 CI 下的偶发失败：
  子进程探针由每 100ms 调用 PowerShell/WMI `Get-CimInstance`（查询失败被静默当成无子进程）
  改为直接读取 Win32 Toolhelp32 内核进程快照，失败时报告真实 OS 错误。
- CI 构建加速：`plugin-matrix.yml` / `release.yml` 接入 `Swatinem/rust-cache` 缓存依赖编译产物，
  以 OS 级 `shared-key` 打通 `matrix` / `sample-tests` / `package` 的缓存复用（`lint` 独立共享），
  并移除 `plugin-matrix.yml` 中 `cargo build --release -p oj` 的重复重编步骤。
- 清理 CI 告警：Windows 下 `WorkerSlot` 的 RAII 字段 `job` 更名为 `_job`（仅经 `Drop` 关闭
  Job Object 句柄，消除 `dead_code` 刷屏告警）；`actions/setup-java` 升至 `@v5`（Node 24，
  消除弃用告警）。
- 修复 Linux/macOS `config_api_e2e` leader 强杀补员用例偶发 30s 超时：原夹具无任何 cron/池化
  任务（leader `TaskPool=None`），断言却接受 404 碰运气通过；现补入真实 cron 任务并断言
  补员后 `/tasks` 返回 200 且包含该任务，失败时输出响应体便于定位。

## v0.2.0

**表配置管理（`--config` DSN + `_system/config` CRUD + 父子进程热换代）**：

- 版本推进至 `0.2.0`；分阶段交付 `--config <DSN>` 表配置源、superadmin 鉴权的
  `_system/config` CRUD 与跨平台 supervisor/worker 零停机滚动换代（详见
  `docs/superpowers/specs/2026-11-11-table-config-overlay-design.md`）。

**`oj serve` 父子进程监督者（默认开启）**：

- `oj serve` 默认以 supervisor/worker 形态启动：父进程持监听 socket，业务跑在
  worker 子进程里（监听 FD 继承）。`server.worker_processes`（`0` = CPU 核数）
  多 worker，**Unix 与 Windows 均支持 N+1 滚动换代**（Windows 监听共享经
  `WSADuplicateSocketW`，多进程 accept 由 winsock 分发；公平性不保证，运行时
  验证需 Windows CI）。滚动换代任意时刻存活 ≤ N+1。`OJ_SUPERVISOR=off` 回退
  v1 单进程形态（仅 YAML 模式；DSN 强制监督者）。
- 零停机语义：`POST/PUT` 触发的换代先拉新槽 Ready 再排空旧槽；调用方槽排最后
  且 held 到响应写回后；`server.drain_timeout` 界定排空上限，超时强杀。
  最坏换代耗时 ≈ `N × (worker boot + drain_timeout)`。
- 崩溃自愈：worker 退出/被杀自动补员（3 次重试）；supervisor 自身退出即随
  systemd/K8s 重启策略恢复。

**`--config` 双形态**：

- `-c` 指向 YAML 文件 → 原行为（磁盘 diff 热更）；指向 DB DSN（`mysql://` /
  `postgres://` / `sqlite://…`）→ 配置存 `_oj_config` 表：首启缺表自动建表并从
  `config.yaml`（或内置最小配置）导入；`OJ_SUPERVISOR=off` 在 DSN 模式报错。
- 新 CLI：`oj config init [--dsn …] [--from config.yaml] [--dry-run]`（无
  `--from` 时用内置最小配置初始化，无需额外文件）与 `oj config export --dsn …
  [--include-pending] [-o file]`。

**`_system/config` CRUD（DSN 模式）**：

- `GET` 返回脱敏 `doc` + supervisor 元数据（`sha256`/`apply_status`/`generation`/
  `workers[]`/`leader_status`）；密码/密钥类字段一律 `******`。
- `PUT`（superadmin）：`{"patch": {段: 值|null}}` 或整份脱敏 doc 回写——回写中的
  `******` 占位按 masked 路径自动还原为库存原值（仅占位路径允许 `******`）；
  `?wait=0` → `202` + `rollout_id`（仅暂存），缺省同步等换代完成。
- `DELETE ?section=<名>`：段置空墓碑；`auth`/`db`/`server` 保护段需
  `&confirm=reset-<名>`。
- `POST ?revert=1` 清未提交暂存；`POST ?rollback=1` 回滚到上一代 doc；
  `POST`（空 body）为 v1 触发语义（DSN 模式下会合并已暂存段一并换代）。
- 写门禁：`auth:` 已配 → 必须验签通过且 `roles` 含 `superadmin`（匿名 401、
  普通用户 403）；未配 `auth:` → 仅回环可写。`GET` 要求认证（匿名即使命中
  `anonymous_paths` 也 401）。YAML 模式 `PUT`/`DELETE` 恒 `409`（走 POST 触发）。
- 冻结契约：`platform`/`fs` 段变更只报 `restart_pending` 且**不随换代生效**
  （自提权封堵），supervisor 重启后才生效；其余 `restart_pending` 段（vars/db/…）
  随换代生效——「需重启」由滚动换代本身兑现。

**文档**：`docs/devkit/api-manual.md`（`_system/config` CRUD 语义与状态码）、
`docs/ops-manual.md`（systemd/K8s 探针与 `TimeoutStopSec`）、`docs/devkit/SKILL.md`
（陷阱速查）同步更新。

## v0.1.159

**评审收口修复（v0.1.148..HEAD 高优评审 8 项）**：

- **FIX-1（jobs `overlap=queue` 提升闭环）**：`release` 提升排队项后预留 30s 租约并落
  `JOB_PROMOTED` 审计；同一 `owner` 未过期租约的 `jobs.acquire` 幂等返回既有 `fence`，
  被提升实例轮询 `acquire` 即领到同一令牌（此前提升后无人持有可执行凭证，排队任务悬空）。
  `ddl_cache` 改存 `Weak<dyn DataAccessor>` + `Arc::ptr_eq` 校验，修掉连接析构后地址复用
  跳过建表的 ABA 竞态。devkit 场景 94 改为可照抄的有界轮询领取范式。
- **FIX-2（热更 `work` / `chrome` 归 `restart_pending`）**：`chrome` 补入
  `known_top_level_keys()`（此前改动完全进不了 diff），`work` / `chrome` 随进程级单例
  `WorkerManager` / `ChromeManager` 如实报 `restart_pending`，不再假 `applied`。
- **FIX-3（DuckDB 字面量/注释误报）**：`sql.parse(..., {dialect:"duckdb"})` 未覆盖构造扫描前
  等长屏蔽单引号字符串、双引号/反引号标识符与 `--`/`/* */` 注释，`'QUALIFY'` 等字面量或
  注释中的关键字不再误抛 `unsupported_duckdb_syntax`，真实构造 `offset` 不漂移。
- **FIX-4（vector 票据有界）**：`VectorProgressRegistry` 容量封顶 4096，FIFO 淘汰最老票据。
- **FIX-5（Worker `budgetMs: 0`）**：`new Worker(..., {budgetMs: 0})` 与 `w.post(..., {budgetMs: 0})`
  视为未声明回落缺省预算（对齐 task 平面），不再武装 0ms 看门狗首跑即杀。
- **FIX-6（Windows Chrome profile 防误删）**：非 Unix 平台无进程探活原语，跳过跨 pid 的
  `.oj-chrome/p<pid>` 清扫，避免同 `config_dir` 第二进程删掉首进程活 profile。
- **FIX-7（模块 `jobs.<name>.timeoutMs` 生效）**：写入 `TaskEntry.budget_ms` 并透传
  `OnceJob.budget` 至 `run_task` 看门狗，不再只校验不执行。
- **FIX-8（sheet `engine_deferred` 暂存回收）**：inline `open` 遇引擎 off-loop 提前返回时
  立即删除暂存工作簿与目录，不再滞留 TMPDIR 等 1 小时孤儿清扫；补测试桩 `close` 回收
  与轮询内重跑清扫，修掉并行用例顺序/mtime 粒度竞态。

**文档治理（插件文档归集）**：

- **DOCS-1（目录迁移）**：`docs/plugins/` 整体迁入 `docs/devkit/plugins/`（随发行包
  `devkit/` 一同交付），全仓活跃文档、CLI 帮助、代码注释与运行时报错文案中的旧路径同步更新。
- **DOCS-2（补齐第一方插件文档）**：新增 `oj-db-mysql` / `oj-db-postgres` / `oj-kv-redis` /
  `oj-blob-s3` / `oj-bus-kafka` / `oj-bus-rabbitmq` / `oj-es` / `oj-mail` / `oj-ldap` /
  `oj-sheet-framework` 十篇插件文档，并给 `oj-auth` / `predict` / `jdbc` 补充 Mermaid
  架构/时序图；每篇含设计/架构、配置、能力边界、可照抄应用示例与构建/测试要点。
  `plugins/README.md` 重写为 13 个第一方 crate 的唯一总索引（含发现与装配规则速查）。
- **DOCS-3（去重单一来源）**：`docs/api/06-db.md`..`13-ldap.md` 的「插件实现」节收敛为指向
  `docs/devkit/plugins/` 的短指针；`api-manual.md` 的 `predict.run` 引擎契约/合规运维细节
  指向 `plugins/predict.md`；`plugin-development.md` §5.1 骨架细节指向
  `plugins/oj-sheet-framework.md`；精简 `docs/devkit/README.md` 手册索引单元格并新增
  `plugins/` 入口行。

**升级链路缺口修复（阶段 1 / P0，按四路评审修订的分阶段计划推进）**：

- **UPG-04**：api.ts 跨路由 import 守卫前移至 `checks::run` 作为 S009，`oj build --check` 与
  `oj test` 前置拦截生效；错误文案附 `_shared` 下沉指引；修复 `api.ts?query` specifier 漏检。
  详见 `docs/plans/2026-12-13-oj-bin-upgrade-gaps-design.md`。
- **REQ-A4（阶段 2）**：新增 `db.describe()` 透出装配期冻结的方言描述符
  `{dialect, capabilities, idQuoting, vendorDialect?, vendorCapabilities?}`；扩展 `DialectInfo`
  冻结 vendor 能力矩阵（往返无损、旧插件零新增键 LSP 兼容、坏形状 fail-loud）；`oj-db-jdbc`
  `describe()` 追加七方言 `vendorCapabilities` 矩阵（dialect 仍 `"jdbc"`），插件版本 bump 至
  `0.1.143`。vendor 值仅作能力路由，不进 SQL 标识符；七方言 catalog/listTables 仍受门控，
  统一面待后续阶段。  `global.d.ts` 补 `DbDescribe` / `db.describe()` 声明。
- **REQ-PREDICT 取消语义（阶段 3）**：新增 `predict.cancel({ticket}|string)`（owner/tenant 门：
  跨主体抛 `OJ_PREDICT_FORBIDDEN`、未知票 `{cancelled:false}` 幂等、重复 cancel 恒 true），
  置位 `CancelledTicketRegistry`（进程级单例，经 Extras 注入所有 Bridge，避免 `Arc::get_mut`
  panic）后引擎迟到结果丢弃并审计 `cancelled_late`；`run` 超时分支改为有界 await 引擎
  `cancel`（≤1s，审计带 `capabilityMissing`/`cancelAcknowledged`），引擎未实现 cancel 不回归
  靠 `deadlineMs` 兜底。`run` 入参透传 `deadlineMs`（=`predict.serverTimeoutMs`，缺省回落
  `timeout_ms`），引擎须据此自中断（资源回收第一责任方）。`oj-predict` mock 实现幂等 cancel
  登记，插件版本 bump 至 `0.1.1`；`PredictRunTrace` 增 `cancelled` 字段，`global.d.ts` /
  devkit 四件 / `docs/plugins/predict.md` 同步；22 单测 + e2e 全链绿。
- **REQ-PARSE duckdb + 递归血缘（阶段 4）**：`sql.parse` 方言表增 `duckdb`——5.4.0 无原生
  方言，走「pg 兼容子集转写 + fail-loud」：标准 SELECT/CTE/JOIN/WHERE/GROUP BY/ORDER BY/
  LIMIT、`::` cast / `ILIKE`、反引号标识符（转写 pg 双引号，跳过单引号串）按 postgresql
  解析并回显 `dialect:"duckdb"`；`QUALIFY`/`PIVOT`/`UNPIVOT`/`read_*()`/专有时间函数/
  集合 cast 抛 `unsupported_duckdb_syntax`（附 `construct`/`snippet`/`offset`），不静默降级。
  新增顶层字段 `sourcesRecursive`（与 `lineage` 平行同序，沿 CTE/派生递归穿到基表、每条
  `sources[].path` 带别名链）——**`lineage.sources` 单层口径冻结不变**，既有摄入零改动；
  去重键含 path（DAG 重复引用不误判环）、`visited` 栈式回退、自引用抛 `lineage_cycle`、
  深度 >32 抛 `lineage_depth`（不栈溢出）。`global.d.ts` 增 `SqlParseRecursiveSource` /
  `sourcesRecursive` 声明；devkit 四件（api-manual §6 + 错误表三行 + 迁移说明、SKILL 陷阱
  两行、场景 86、README）+ 7-bit ASCII 门禁；28 单测全绿（21 既有不回归 + 7 新增）。
- **REQ-HNSW vector.* 合规网关（阶段 5）**：新增 `vector` 全局五原语
  `createCollection` / `upsert` / `search` / `migrate` / `progress`——依赖 spike 实证核心
  依赖树无 HNSW/vector crate（零新依赖），核心不内嵌算法、只做校验核 + predict 式收编网关；
  后端泛型轴插件（部署侧自备 pgvector / 外部服务 / 内存）经 `vector.axis`（默认 `vector`）
  收编出 `axis()` 公开面（只可经网关触达，缺席报 `OJ_VECTOR` 不静默降级，与 `mgmt.axes` /
  `predict.axis` 重叠装配期 fail-fast）。collection 白名单 fail-closed（`OJ_VECTOR_SCOPE`，
  空名单 = 一切被拒，名只匹配不拼 SQL）、维度/数量/metric 上限 fail-loud（`OJ_VECTOR_DIM`，
  缺省 maxDimension=4096 / maxVectors=1,000,000，metric ∈ cosine|l2|ip）、维度一致性由后端
  校验；`migrate` 返 ticket 立即交付（免宿主超时窗口），进度由插件持有、网关 `progress(ticket)`
  按需轮询（GenericVtable 单向 call，进程级注册表跨 bridge 共享，pending→running→done|failed，
  未知票 fail-closed）；reembed 在 JS handler 侧编排（无 FFI 回调缺口）。
  `global.d.ts` 增 `VectorApi` / `VectorProgress` / `VectorMetric`，devkit 四件（api-manual
  §6 vector.* 节 + §13 限制行、SKILL 陷阱四行、场景 93、README）+ 新 `tests/plugins/mini-vector`
  e2e 夹具；5 单测 + 2 e2e 全绿。
- **REQ-CQ-01 模块级多租户调度（阶段 6）**：新增 `jobs.*` 六原语
  `acquire`/`check`/`renew`/`release`/`audit`/`auditQuery`（DB 租约 + fencing 网关）。
  一致性机制 D2 经 KV CAS/setnx spike 实证后定为「DB 租约 + fencing 为权威」——KV CAS
  能跨实例互斥/续期但无队列原语、审计天然属 DB，降为单机/无 DB 降级快路径；fencing
  token 复用 `_oj_sequences` 持久单调，副作用前 `jobs.check` 比对拒过期重放。
  `(job,tenant,slot)` 三元组租约，`oj_job_lease`/`oj_job_queue`/`oj_job_audit` 框架表
  （不进业务 schema），审计可按 job/tenant 检索（含实例标识）。`overlap=skip`（记
  `JOB_SKIPPED`）/ `queue`（入队、release 时按新 fence 提升最老项串行化，上限 10000
  满报 `OJ_JOB_CAPACITY`）。无 `default` 库/DB 故障 fail-fast（`OJ_JOB_DB`），绝不静默
  退化为单机假单飞。模块 `manifest.yaml` 增 `jobs:` 声明（`JobSpec`：cron/handler/
  tenantScope/overlap/timeoutMs），结构检查 **S010** 静态校验；每实例投递路径经
  `TaskRegistry.mark_module_job` 与站点 crontab 单机权威（`resume` 闸）隔离，同名
  fail-fast。`release_core` 用 `Release` 三态枚举（Stale/Done/Promoted）区分「陈旧未释放
  / 已释放无排队 / 已释放并提升」，修复成功释放被误报 `released:false`（回归测试钉死）。
  `global.d.ts` 增 `JobApi`/`JobKey`/`JobAuditEvent`/`JobOverlap`，devkit 四件（api-manual
  §2 manifest jobs: + §6 jobs.* 节 + §13 限制行、SKILL 陷阱四行、场景 94、README）+ 7
  单测 + 2 e2e 全绿。
- 设计稿 + 四路评审处置 + 分阶段实施计划落盘（本版后续阶段按计划推进并补记）。

## v0.1.158

**sheet 泛型轴框架骨架 `plugins/oj-sheet-framework`（rlib，上游维护）+ 评审收口**：

- **框架骨架**（3247a5e）：下游 sheet 插件（oj-xlsx-sheet）可依赖的泛型轴适配层——
  `GenericVtable` 装配（`sheet_vtable()`）+ `register_engine` 引擎注入点
  （`SheetEngine::handle_line` trait）+ 19 op 词表门禁 + `MAX_INLINE_ARGS`（256KiB）
  / inline open 专属 64MiB 双档上限 + §3.4 信封 + `requestId` 注入 + inline 字节
  自暂存（`open.bytes` base64 → `sheet-stage-<pid>-<seq>/` 临时文件 → session 簿记
  → close 回收）。本 crate 非 cdylib、不声明 `oj_plugin_entry!`（CLAUDE.md 例外条目）；
  `descriptor(name, semver)` 由下游传入（abi/fingerprint 框架钉死）。
- **评审收口**（fdb1fdc，阻塞项 5）：引擎 panic 后锁 poisoned 永久停摆 →
  `into_inner()` 收敛；同步引擎调用钉死宿主 bridge 线程 → 分发卸载到框架自有
  tokio 运行时（`spawn_ffi_future`，kafka/s3 同先例）；ASCII 白名单把中文文件名
  剁成裸扩展 → 保留非 ASCII（只剥分隔符/控制字符，尾点尾空格 Windows 兼容）；
  recalc 多线程 off-loop 响应丢失 → 结构化 `engine_deferred` 信封（点名
  `single-thread` feature）；`descriptor` semver 钉框架版本 → 下游 pin 永不匹配
  （随骨架一并修正）。
- **卫生项**：unstage 移到引擎 close 之后（Windows 句柄竞态）；inline open 前
  清扫 own-pid 孤儿暂存（TTL 1h，STAGED 在册跳过）；`payload_too_large` 文案指向
  真实可行替代（blob-key 未接线不再误导）。测试 6 条（含孤儿清扫腿，crate 测试
  串行门消除 sweep 与 staging 并行竞态）。

## v0.1.157

**sheet 分发绑定评审修复两条（/code-review v0.1.156 增量；行为契约见场景 92）**：

- **args 形态门**（`src/bridge/bootstrap.js`）：`sheet.<op>(args)` 强制单普通对象——
  字符串/数组/`Date`/TypedArray 会被 `Object.keys` 整形成索引对象、预期载荷静默丢失
  （`sheet.open("f.xlsx")` 曾派发 `{"0":"f",...}`），现绑定层立即 throw
  `invalid_request`（`e.message` 点名 op 与 docs/19 §3.2）。
- **`ojBytesToB64` 分块 0xC000 → 0x7800**：评审指出 apply 参数量对栈深敏感，
  49152 砍半递归余量；0x7800（3×10240）保住「3 的倍数无中间 padding」不变量并
  恢复 v0.1.155 时代的 0x8000 级安全边际。行为不变（仍是整串规范 b64）。

裸调用形态（`sheet()` / `String(sheet)`）维持与 `axis()` 面同形的 V8 标准错误
（评审第 1 条拒改：加 callable target 会让 `String(sheet)` 从抛错变为返回源码；
fail-loud 红线本义是「绝不静默」，各形态均已满足）。

## v0.1.156

**sheet 轴分发管道落地（docs/19 S1/S2，泛型轴通道；v0.1.152 抛错桩解除）**：

- **分发通道**（`src/bridge/bootstrap.js`）：sheet 轴插件经 `generic(sheet)` 声明
  （GenericVtable，零 ABI 变更），`sheet.<op>(args)` 经 `op_axis_call("sheet", …)`
  分发并解包 oj-office docs/19 §3.4 响应信封——`ok` → resolve `result` 本体；
  `ok:false` → throw `Error`（`e.code` = `error.code`：`unknown_op` /
  `payload_too_large` / `invalid_request` / `invalid_json`…）；非信封返回值原样透传。
  19 op 词表逐字透传（docs/19 §3.2），词表外 fail-fast。缺插件调用 fail loud
  （`unknown generic axis 'sheet' (available: [...])`）；属性**访问**不抛（懒派发）；
  `sheet.then === undefined`（不可 thenable）。
- **字节面（S2 约定）**：args 顶层 `Uint8Array`/`ArrayBuffer` 字段绑定自动 base64
  （浅层；响应侧 handler 自行 `atob` 还原）；内联 JSON 上限 256 KiB（插件侧
  `payload_too_large`）；更大字节按约定走 blob 键（`blob.writeChunks`）。
- **`ojBytesToB64` 分块修正**（`src/bridge/bootstrap.js`）：分块从 0x8000（≡2 mod 3，
  每块 b64 末尾带 `=`）改为 0xC000（3×16384）——拼接结果即整串规范 b64，杜绝
  atob 遇**中间 padding** 提前截断（sheet 内联字节 64KiB 往返实测只解出首块）；
  同型隐患惠及 `bridge.call` 大 body。apply 参数量仍在限额内。
- **装配规则**（`oj/src/serve_cmd.rs`）：v0.1.152 的「generic 声明 sheet 保留名拒载」
  解除，改为 **typed SheetVtable 槽与 `generic(sheet)` 声明互斥**（同现装配期整包
  拒载，文案逐字冻结）；typed 槽保留为能力探测/对拍面（无 JS 分发）；两个 generic
  `sheet` 提供者仍受单提供者规则拒（v0.1.54 原口径）。
- **分发夹具** `tests/plugins/mini-sheet-axis`（`generic(sheet)`）：19 op 词表门禁 +
  §3.4 信封 + 会话簿记（open/read_range/close/cancel）+ find_cells 回声（内联保真腿）
  + 256KiB 上限腿；随仓双跑（plugin_loader 契约 + mod_tests JS e2e 全链）。
- **文档**：api-manual §6「sheet 轴」改写（分发语义/信封/字节面/互斥）+ 全局表两行
  更新；SKILL 陷阱两行更新；scenarios 场景 92 新增；README v0.1.156 段；
  plugin-development §3/§5 轴名口径同步；CLAUDE.md 全局清单补 `sheet`。

## v0.1.155

**Windows 构建修复（cdp.rs 三处 cfg 门）**：

- **`process_group` 属性门**（`src/bridge/cdp.rs`）：spawn Chrome 前置进程组隔离原写在
  `if cfg!(unix) { ... }` 运行时门内——`cfg!()` 在 Windows 上只求值为 `false`，代码体仍
  参与类型检查，`std::os::unix::process::CommandExt` 直接 E0433/E0599 编译失败。改为
  `#[cfg(unix)]` 属性块，Windows 侧不编译（port 通道自持 `child` 字段，行为不变）。
- **`io::{Read, Write}` import 门**：两 trait 仅被 `#[cfg(unix)]` 的 Pipe 腿消费
  （Port 腿走 `futures::SinkExt`/`StreamExt`，`spawn_stderr_tail` 的 `r.read` 走泛型
  bound 解析），Windows 上报 unused import——import 行加 `#[cfg(unix)]`。
- **`read_chunk` 的 `buf` 门**：缓冲仅 unix Pipe 腿读，Port 腿收整帧文本不碰缓冲——
  fn 上加 `#[cfg_attr(not(unix), allow(unused_variables))]`，签名与调用方不动。

## v0.1.154

**遗留台账清理（计划 `docs/superpowers/plans/2026-12-08-v154-ledger-cleanup.md` Task 1；
P4 终审点名的两处资源隐患 + worker 直测缺口 + 死键）**：

- **FrameBuffer 容量归还**（`src/bridge/cdp.rs`）：单条大消息（256MiB PDF 级）解析
  完且 buf 已空时，capacity 超 8MiB 阈值即缩回 64KiB——此前 reader 缓冲随最大
  消息增长不归还，数百 MiB 常驻到实例死亡。仅在 buf **已空**时归还（半条残留
  重置会丢数据）；回归腿 `frame_buffer_capacity_reclaimed_after_large_message`
  （9MiB 消息解析后 `buf_capacity()` 断言 ≤ 8MiB+余量，观测口为 `#[cfg(test)]`
  方法）+ 归还后常规消息解析不受影响。
- **FrameBuffer 扫描游标**：增 `scanned` 游标跨 `next_message` 调用保留（从上次
  扫描位续扫 NUL，命中消费随 drain 归零、feed 追加保持）——消除每次从 0 重扫的
  O(n²)。行为钉 `frame_buffer_cursor_no_rescan`（两条 1MiB 消息拼接一次喂入各自
  正确解析 + 截断喂入游标停安全位、补齐照常产出；O(n²) 不可直接断言，以顺序
  解析正确性钉）。
- **pending 取消墓碑**（同文件）：`mark_cancel` 由「置位滞留到实例死亡」改为
  **即时移除条目** + id 记取消墓碑 FIFO（`VecDeque` cap 1024，照 blob
  FINISHED_TOMBSTONE_CAP 先例形态；超限淘汰最早——id 单调不复用，淘汰后迟到
  响应按未知 id 自然丢弃）；`route_message` 迟到响应查墓碑显式丢弃、不复活槽位。
  此前无应答的超时 rpc 各占一条直至 Die/实例死亡，长寿命进程无界累积。回归腿
  `cancelled_entry_tombstone_drops_late_reply`（post → cancel → 同 id 迟到响应
  丢弃无复活 + 1025 笔取消后最早墓碑淘汰）；`PendingEntry.cancelled` 位随移除
  语义退役（墓碑即取消记录）。
- **worker 直测腿 ×2**（`src/bridge/cdp_tests.rs`，补 worker isolate 全套 global
  面的真行为缺口）：
  - `worker_blob_chunks_leg`（非 env-gated，LocalBlob 真装配）：worker entry 内
    `blob.writeChunks` 两块上传 → `for await blob.readChunks`（chunkBytes=4）分块
    读回拼接逐字节还原 + 分块数短读收尾形状钉。
  - `worker_chrome_evaluate_leg`（`#[ignore]` + `OJ_TEST_CHROME=1` 门）：worker
    make 注入同一 ChromeManager → entry 内 `chrome.navigate` + `chrome.evaluate`
    断言行为值 6*7===42（worker isolate 的 chrome.* 全套 global 直测，此前仅主
    isolate 通道有真腿）。
- **probe-wasm 死键清理**（`oj/src/probe_cmd.rs`）：`out.growRet` 键删除（写入后
  无任何读者；`mem.grow(1)` 调用保留——`memPages` 判据依赖扩容后的 buffer）。
- **卫生批**：清理 8 处历史误提交 `.tmp` 残留；`sample/global.d.ts` 补 P1a–P4 面
  类型（putStream 族 BigInt 句柄 / readChunks·writeChunks / chrome.* 四原语 /
  sheet 桩 never——BlobApi/BlobGlobalApi 分面与 bootstrap 挂载同构，tsc 正负例
  冒烟验证）；blob-guide §7.1 收编 chunk 通道语义（8MiB/already-finished/无
  `[blob.<code>]` 前缀边界）；scenarios 场景 89 验证注释对齐 helper 返回形态；
  ASCII 红线补注 lazy ESM 编译期生效（本机 CLAUDE.md + tracked 镜像
  docs/dev-guide.md §11.3）。

**审查修复（v0.1.148→HEAD 全量代码评审 7 项；1 important + 6 nit 全落）**：

- **WorkerHandles 句柄表 reap**（`src/bridge/work_pool.rs`，important）：条目此前
  只增不减——terminate 刻意保留（终审 Minor#5）+ 看门狗/OOM/idle 清扫死亡的
  条目同样留尸，runtime 池化跨请求复用下每 runtime 无界累积。现 `op_work_new`
  生成新句柄时按 manager dead 门禁 `retain` reap。Minor#5 语义不变（terminate
  到 reap 之间同句柄 post/recv 仍 kind=terminated，`js_post_after_terminate_…`
  原腿钉）；reap 后旧句柄落 `unknown worker handle`（crashed）——新腿
  `js_handle_entry_reaped_on_respawn` 钉。manager 增 `is_dead` 观测口。
- **任务 `budgetMs = 0` 当缺失**（`oj/src/tasks.rs`）：0 原样通过声明扫描 →
  看门狗 0ms 立即超时，任务首跑即 Failed 且日志误导「loop_body timeout (0ms)」
  永不恢复。extract 改为只认正整数；BDD 腿补 `= 0` → None 断言。
- **`post(msg, {budgetMs})` 非整数误报 circular**（`src/bridge/bootstrap.js`）：
  `{budgetMs: 0.5}` 在 serde_v8 边界即失败，被 catch 笼统映射「message not
  serializable (circular?)」。胶水先 `Number.isInteger` 校验，非法值回落句柄
  缺省（与既有「非法值回落」文档口径一致）。
- **chrome navigate 旧 tab 泄漏**（`src/bridge/cdp.rs`）：stale-session 回退只开
  新 tab 不关旧——外部关闭时 no-op、rpc 瞬时误报时旧 tab 活着累积死标签页。
  回落前尽力 `closeTarget` 旧 target；无 session 但槽里残留旧 target 的不一致态
  同样先关再开。
- **chrome `close_target` 清槽时机**（同文件）：原无条件清槽——rpc 失败
  （Timeout/瞬断）时 tab 多半还活着，后续 `ensure_session` 再开一个，旧 tab
  泄漏到实例死亡。改为仅 rpc 成功清槽；残留槽位由 navigate stale-session 回退
  收敛。
- **worker heap 50% 闸与 isolate 实际限额同源**（`src/bridge/work_pool.rs`）：
  `WorkerCore.heap` 原只算 `显式参.or(default_heap)`，缺 stable 回落——
  default_heap=None 的装配下 worker_main 用 `stable.js_heap_limit` 建 isolate，
  post 闸却看不到，`min(max_message, heap/2)` 静默放宽。改 `AtomicUsize`
  （`usize::MAX` = 不限额），worker_main 解析出稳定缺省后回写，spawn 与闸同源。
  显式/default_heap 路径零漂移（T6 原腿 `heap_half_gate_blocks_early` 绿）。
- **worker 容量耗尽不再报 `EntryCrashed`**（同文件）：`SpawnError` 增 `Limit`
  变体——「worker entry crashed: worker limit reached …」误导排查 entry 文件；
  现逐字输出冻结文案 `worker limit reached (live=N, max=M)`（devkit 文档行
  不变），`nested_worker_shares_quota` 文案腿绿。

## v0.1.153（未发布，未打标签）

**P4 框架侧（计划 `docs/superpowers/plans/2026-12-08-p4-cdp.md`；Task 1 CDP 底座 +
Task 2 `chrome.*` JS 全局与 `chrome:` config 接线 + Task 3 probe 注册/devkit/收口，
三任务全落）**：

- CDP 客户端底座 `src/bridge/cdp.rs`（REQ-U7a）：双通道传输——unix 主路径
  `--remote-debugging-pipe`（fd3=宿主写命令 / fd4=Chrome 写协议消息，`pre_exec`
  dup2，父进程死则 Chrome 读到 EOF 自杀；**帧语义经真 Chrome 冒烟核实：逐条
  JSON 文本 + NUL（0x00）分隔，无长度前缀**——Chromium `devtools_pipe_handler.cc`
  ASCIIZ 模式逐字节扫描 0u 分段，两侧对称）；`portMode`/非 unix 落
  `--remote-debugging-port=0`（stderr 解析 `DevTools listening on ws://…` →
  tokio-tungstenite，每条 text 帧即完整 JSON，归一化补 NUL 进同一增量解析器）。
  专属泵线程（own current_thread runtime，空闲停靠 = tokio mpsc recv）进程级单例；
  pending 表 FfiGuard 语义（awaiter drop = 取消标记，pump 迟到写结果 = no-op 并
  回收槽位；实例级死亡 funnel 只落该实例的 pending，并发实例不互踩）；Chrome 进程
  `process_group(0)` + 显式 `kill(-pgid, SIGKILL)` + waitpid 收尸。
- `ChromeManager` API（T2 依赖冻结）：`new(cfg, root)` / `launch` / `navigate` /
  `evaluate`（`EvalOutcome` = JSON 值 + 异常形态区分）/ `print_to_pdf` /
  `set_script_execution_disabled` / `close_target` / `shutdown_join`；错误
  `ChromeError::{NoChrome, Launch, Transport, Timeout, PayloadOverLimit{got,limit},
  TargetClosed}`（NoChrome 冻结文案 `chrome: no Chrome/Chromium found (set
  chrome.path or CHROME_PATH)`）。断线/崩溃退避重拉（500ms 起 ×2，最多 3 次）→
  熔断 `Launch`；profile = serve 生命周期目录下 per-instance 子目录（并发实例共享
  同一 user-data-dir 会撞 Chrome ProcessSingleton——真 Chrome 实测），spawn 前
  sweep 上次残留；体积闸：evaluate 返回 > 10MiB、printToPDF 输出 > 256MiB →
  `PayloadOverLimit`（冻结文案 `chrome: payload exceeds <n>MiB limit`，n = 闸值
  MiB 数）；sandbox 默认保留（默认参数**不含** `--no-sandbox`，容器场景经
  `chrome.args` 显式声明——登记在 devkit，随 T3 落）。
- `probe-cdp` 探针（第七探针，**已注册进 `probe_defs`（Task 3）**，`--probes cdp`
  指名合法；skip 管道首次真用）：无 Chrome（候选查找落空）→ **skip verdict（exit 3
  未豁免 / CI 门禁 `--allow-missing cdp` 后 0；detail 说明 set CHROME_PATH/chrome.path）**
  ——**skip≠fail：任何环境下探针不红**；有 Chrome → 五腿 launch → navigate（data: URL）→
  evaluate("1+1")===2 → `setScriptExecutionDisabled(true)` 后页面脚本失效 →
  re-enable 恢复（marker 7）→ printToPDF 非空 %PDF → close + shutdown_join（metrics
  `transport`/`pdf_bytes`/`legs_failed`）。
  **真 Chrome 冒烟核实的两个边界**：① disable 后 `Runtime.evaluate` 仍可用、页面
  脚本不执行——失效判定唯页面级 marker 可观测；② `Emulation` 是 per-session 的，
  同实例导航复用同一 tab 会话（每次换 tab 会静默复位脚本开关）；导航就绪用
  `document.readyState` 轮询（pipe 通道比事件更稳，不受 `Page.enable` 域缺席影响）。
- **`chrome.*` JS 全局四原语（Task 2，REQ-U7a）**：`chrome.navigate(url)` /
  `chrome.evaluate(expr)`（resolve JSON 值；页面异常 reject 带异常文本）/
  `chrome.printToPDF(opts?)`（resolve Uint8Array，opts 透传 Page.printToPDF）/
  `chrome.setScriptExecutionDisabled(bool)`——handler/worker 通用（serve/exec/test
  三形态同一装配点接线）。**单实例语义**：原语隐式作用于当前活跃实例（无实例懒启动 +
  复用，崩溃退避重拉）；maxInstances > 1 分派仅 Rust API 面。错误信封
  `{error:true, kind:"chrome", message}`——kind 单值 `chrome` 为本轴新增判别值；
  NoChrome 冻结文案 `chrome: no Chrome/Chromium found (set chrome.path or
  CHROME_PATH)`（裸嵌入式未注入 manager 同文案 fail-closed）。manager 调用为同步
  阻塞，async op 内 `spawn_blocking` 包裹（current_thread runtime 实测可达）。
- **`chrome:` config 段（Task 2）**：`path` / `args` / `port_mode` / `max_instances`
  （serde default，段缺省 = 自动探测系统 Chrome：`CHROME_PATH` env → 平台候选）。
  ChromeManager 进程级单例槽（`Mutex<Option<Weak>>`，**不用** work_slot 的
  OnceLock——悬垂 Weak 需显式换代，OnceLock 二次 set 静默丢弃会让此后每次装配各自
  新建）；profile 目录按进程分目录（`<config_dir>/.oj-chrome/p<pid>/chrome-profile/inst-<id>`，
  两进程不互踩 ProcessSingleton）；**配置以进程内首次装配为准**（热更沿用同一
  manager，段变更须重启）。见 `docs/devkit/api-manual.md`「chrome」节（含 kind 表）。

- 测试：帧层单元（完整/截断/拼接/损坏/在途超限 + JSON-RPC id 匹配/事件不误伤 +
  pending 取消无泄漏 + 单实例死亡不牵连 + 体积闸文案逐字）无 Chrome 全跑；真
  Chrome 集成腿 `#[ignore]` + `OJ_TEST_CHROME=1` 门（五腿 + shutdown 不挂死 +
  `concurrent_targets_no_crossfire` 两实例并发 evaluate 各自返回）。Task 2 增补：
  `chrome_global_reachable_and_errors_frozen`（无 Chrome env 下 JS 通道 reject 信封
  kind=`chrome` + 冻结文案逐字；候选表 cfg(test) 注入点 + ENV_LOCK 串行守卫）、
  `chrome_config_wiring_singleton`（两次装配同 Arc，全量并发下验证悬垂 Weak 换代）、
  `chrome_global_evaluate_roundtrip`（真 Chrome JS 通道腿，同门 `#[ignore]`）。
  Task 3 增补：probe 注册表用例六→七（`cdp` 第七位 + `--probes cdp` 合法），
  dead_code 暂挂属性随注册解除。
- devkit 四件（Task 3 对齐）：api-manual §6「chrome」错误信封表补第七行
  `chrome: blocking pool: {e}`（`spawn_blocking` JoinError 臂——manager 线程
  panic / 池关闭可达）；`chrome:` config 段示例键名修正 `maxInstances` →
  **`max_instances`**（实际解析键为 snake_case——camelCase 是未知键**静默忽略**，
  「改了没生效」陷阱，scenarios 场景 90 同批修正）；§11 probe 章六→七探针（`cdp`
  行 + skip 语义 exit 3 / `--allow-missing cdp`）+ 总表行、示例 summary pass 7。
  SKILL 陷阱速查增三行：**无 Chrome skip≠fail**（CI 门禁 `--allow-missing cdp`
  语义）、**sandbox 默认保留**（默认参数不含 `--no-sandbox`，容器经 `chrome.args`
  显式声明）、**printToPDF 256MiB 闸**（`chrome: payload exceeds <n>MiB limit`，
  evaluate 10MiB 同款）。scenarios 场景 90 骨架补
  `setScriptExecutionDisabled(false)` 显式恢复（会话级跨导航保持）+
  printToPDF 返回 Uint8Array **直接 `blob.put`**（免 base64/转码）。README.md
  v0.1.153 条目随收口终稿（Task 1+2+3 合并叙述，冻结文案逐字）。

**终审修复波（评审 Important×3 + Minor#6）**：

- **`launch` max_instances TOCTOU**（`src/bridge/cdp.rs`）：`live_instances()` 读与
  `register_instance`（spawn+握手秒级窗口）之间无原子性——并发双请求同读 live=0 双
  spawn 破 max_instances=1。修法：`in_flight` 占位（「live 计数 + 占位判定 + 占位
  自增」instances 锁内一个原子单元，占位随 `spawn_and_start` 返回释放；spawn 在锁
  外）；`ensure_alive` 的 dead→respawn 同占位（respawn 窗口内并发 launch 不再另开
  实例）。回归腿 `concurrent_launch_respects_max_instances`（真 Chrome `#[ignore]` +
  `OJ_TEST_CHROME=1` 门，错峰双 launch → 至多一成功、live ≤ max）。
- **profile 根跨进程泄漏**：`.oj-chrome/p<pid>` 无 sweep，每次重启净增一个完整
  profile 目录。修法：单例创建时扫兄弟目录 `kill(pid, 0)` 探活（unix；EPERM 保守按
  存活——同 config_dir 多进程部署防误删活目录；非 unix 无探测原语按目录名直删）后
  清无主者（best-effort 静默，`sweep_stale_profile_roots`）。回归腿
  `sweep_stale_profile_roots_deletes_dead_keeps_live`（unix-only，死 pid 删/自身存）。
- **devkit 文档修正**（api-manual §6「chrome」+ scenarios 场景 90 + SKILL 陷阱）：
  ① 并发契约「并发出 PDF 排队而非并行」说法废止——代码无排队，同 tab 并发交错串页
  产出错误结果；改为「chrome.* 无内置排队，**消费方必须单飞**（常驻 Worker 单发派
  发，pdfium 单飞模式即此）」。② `printToPDF({ format: "A4" })` 示例废止——`format`
  是 Puppeteer 层字段、非 CDP 参数，透传下被 Chrome 静默忽略落默认 Letter；示例改
  `paperWidth: 8.27, paperHeight: 11.69`（A4 英寸）。SKILL 陷阱速查增两行（format
  陷阱 + 并发单飞陷阱）。③ api-manual message 形态表补「页面异常裸文本」臂
  （`chrome.evaluate` 页面异常 reject 带裸异常文本，kind 仍 `chrome`）——七→八形态，
  README 条目同步。

## v0.1.152（未发布）

**P3 接线项 + P1.5 框架侧（计划
`docs/superpowers/plans/2026-12-08-v152-helper-sheet.md`）**：

- blob.readChunks / blob.writeChunks 暴露为 blob global 方法——handler/worker 通用可达
  （v0.1.151「仅探针可达」披露解除）。
- sheet 轴框架侧（P1.5 提案态，spec §5.8）：oj-plugin-ffi **SheetVtable 提案**冻结
  ABI 面——两字段 `caps: u64`（首槽偏移 0，能力协商字；bit0 = 基础 open/inspect/apply
  语义占位，后续位随追认任务分配，宿主可零调用读协商位）+ `call(op: RString,
  args: RVec<u8>) -> FfiFuture`（**二进制安全** RPC 面，载荷字节进出，拒绝 JSON-string
  通道——1.33× base64 反模式；插件侧实现须经 `catch_future` 收敛 panic）；
  `sheet` 进 TYPED_AXES（第 10 轴：装配槽 / `provides` / xtask `PRECHECK_AXES` 第五处
  同步）+ mini-sheet 夹具（单轴 sheet cdylib，钉槽位探测与 provides 路径）；
  **`sheet.*` 恒抛错桩**（冻结文案 `sheet axis not provided (plugin oj-xlsx-sheet
  missing or not enabled)`——bootstrap Proxy 任何属性访问/调用即抛，fail loud 不读
  undefined）；**保留名 generic fail-fast**：插件 `generic(sheet)` 声明装配期整包拒载
  （冻结文案 `[oj-plugin] '<plugin>': axis 'sheet' is reserved for the typed sheet axis
  (generic declaration not allowed)`，mgmt/predict 收编同口径）。插件缺位时零行为，
  **op 词表与载荷编码待 oj-office 追认后冻结——分发管道随追认任务落地，勿写 sheet
  消费代码**。

## v0.1.151（未发布）

**P2 框架侧（engine 内置 P2 的本仓部分，计划
`docs/superpowers/plans/2026-12-08-p2-wasm-channel.md`）**：

- `probe-wasm` 探针（REQ-U4）：oj runtime 内 WebAssembly 装载/实例化/线性内存验收
  （手工字节模块 `exports.run()===42` 两腿 + `Memory({initial:1}).grow(1)` → 2 页×64KiB；
  metrics `wasm_bytes`/`exports_ok`/`mem_pages`）。**边界登记**：heap guard（主 isolate
  `js_heap_limit_bytes` 与 worker `heapLimitBytes` 同）**只盯 JS 堆、不覆盖 wasm
  backing store**——线性内存多大都不触发 `js heap limit exceeded`；大线性内存页数预算
  靠消费侧自律，进程级 flag `--wasm-max-mem-pages` 登记为边界、不预防性启用。
- blob chunk 通道（REQ-U5 收口）：put_stream 族 ops + bootstrap 方法（`putStreamOpen` 返回
  不透明 BigInt uploadId）+ `readChunks`/`writeChunks` lazy helper
  （`ext:bridge_ext/blob_chunks_impl.js`，`createLazyLoader` 通道；read 默认 4MiB/块，短读块仍产出、下一 next done；
  write 逐笔过 op、失败 abort 原样重抛）；**8MiB/笔上限**（op 层冻结文案
  `blob put_stream_chunk: chunk exceeds 8MiB limit`，恰好 8MiB 放行）；**行为变更：local 后端
  finish 后 abort 由幂等成功改为 Err `already finished`**（完整文案
  `blob put_stream_abort: upload <id> already finished`；不复写已转正对象；与 s3
  NoSuchUpload 同语义，墓碑 FIFO 淘汰上限 1024，窗口外老 id 仍幂等成功——`multipartAbort`
  的幂等口径不变）；helper 为框架内嵌 lazy 通道，**业务 handler 面包装接线在后续任务**
  （业务代码今天用 putStream 族 + readRange 写等价循环，场景 89）；
  `probe-channel` 48MiB heapBudget 往返验收（4MiB×12 笔 + FNV-1a 相等，判据绑 heap guard
  `heap_fired=false`——判据守护的是 **JS 编排回路在限内**；载荷缓冲驻留（typed-array
  backing store）**不在 heap guard 判据内**（同 wasm backing store 边界：终审负例实测
  48MiB 全量攒单 Uint8Array 再写出 fired=false 照样过，整包驻留靠 8MiB/笔上限 +
  分块循环纪律防），metrics `bytes`/`chunk_bytes`/`heap_limit`/`heap_fired`）。
- pbkdf2 keylen 1MiB 闸（P1a 台账升级条件兑现）：`pbkdf2Sync` 的 keylen 上限 1 MiB
  （排除式 `>`，恰好 1 MiB 放行；冻结文案 `pbkdf2: keylen exceeds 1MiB limit`）——
  单笔派生大分配防线。
- `oj probe runtime` 探针清单四 → **六**（`bundle`/`worker`/`budget`/`nodecompat`/
  `wasm`/`channel`），退码契约与 metrics 键口径不变（消费者只按 verdict 分流）。
- devkit 四件对齐：api-manual（§6 blob putStream 族速查 + helper 语义/接线披露、§5
  node:crypto 行 pbkdf2 keylen 上限、§11 六探针表、§13 增 pbkdf2/8MiB/`already finished`/
  wasm 边界四行）；SKILL 增陷阱四行（大件分块勿整包一口吞 / helper async for await +
  接线披露 / wasm 线性内存不计 heap guard / pbkdf2 1MiB）；scenarios 增场景 89
  （50MB 级分块读写 + FNV-1a 滚动校验和）；README 增本条目。

## v0.1.150（未发布）

**P1a 框架侧（engine 内置 P1 的本仓部分，计划
`docs/superpowers/plans/2026-12-07-p1a-shim-wiring.md`）**：

- **worker 面接线（解 v0.1.149 的「P0 交付面披露」）**：`new Worker` 在 oj serve / oj exec /
  oj test 三形态可用——worker manager 随 Backend 在统一装配点 `assemble_backend` 装配
  单例（`oj/src/app.rs`；经 `OnceLock<Weak>` 槽注入解「manager→make→槽→manager」强环，
  嵌套 worker 的 `StableState.work` 烘焙同链），`work:` 配置段生效；manager 跨热更代际
  存活，reload 换代交接做 `bump_generation` + `sweep_generation` 清扫（钩子上移到放闸
  之前，消除代际竞态窗口）；**嵌套 worker**（worker 内再 `new Worker`）可用且计入同一
  manager 配额（`work.max_workers` 全局共享）。裸嵌入式 Bridge（不经 `App::from_config`）
  无 worker 平面，`new Worker` 仍抛 `worker plane not configured`。spec 解析出的 entry
  无父目录显式报错 `worker entry has no parent directory: <path>`（替代静默）。冻结文案
  全部保持逐字：`worker plane not configured` / `worker limit reached (live=N, max=M)` /
  `worker heapLimitBytes below minimum (32MiB)` / kind=busy / kind=overweight /
  `worker handler returned without postMessage`。
- **REQ-U3 node shim**：`node:crypto` / `node:buffer` / `node:zlib` 定向 shim——
  ① Rust 原语 + op（`src/bridge/node_compat.rs`：sha1/hmac/pbkdf2/aes-cbc/rc4/zlib，
  冻结错误文案 `unsupported cipher: <algo>` / `rc4: key must not be empty` /
  `pbkdf2: iterations and keylen must be positive` / `bad decrypt` /
  `aes-cbc: key must be 16/24/32 bytes (got N)` / `aes-cbc: iv must be 16 bytes (got N)`）；
  ② vendor feross/buffer 6.0.3（`vendor_buffer.js`，lazy ESM、无 `process` 依赖，
  Buffer 承诺面 = 冻结清单）；③ shim 门面三模块逐成员承诺（crypto：createHash[md5/sha1/sha256]/
  createHmac/pbkdf2Sync/randomBytes/createCipheriv/createDecipheriv[aes-128/192/256-cbc+rc4]；
  buffer：Buffer 冻结清单（from/alloc/allocUnsafe/concat/isBuffer/isEncoding/byteLength/
  Buffer.Buffer + 原型 read/write 族）；zlib：inflateRawSync/deflateRawSync——白名单 Proxy，未承诺成员
  逐字抛 `node:<mod>.<name> is not in oj's shim surface (see probe-nodecompat)`，
  含原型成员）；④ loader 映射契约（`src/bridge/module_loader.rs` SHIM_SURFACE）：`node:<name>`
  精确名短路映射、裸名在 node_modules 全程未命中时回落（**node_modules 优先**，装包前后
  行为会变）、子路径（`node:crypto/sub`）不映射、直书 `ojshim:` 拒绝（`'<specifier>' is an
  internal oj shim namespace; import 'node:<name>' instead`）；`Node builtin '<name>' is not
  available in oj runtime` 语义对 crypto/buffer/zlib 三名收窄，其余内建不变。新增
  `probe-nodecompat` 探针（官方测试向量验收承诺面 + throw 文案逐字 + 回落规则）。
- **heap 50% 前置闸（spec §5.1）**：`w.post` 的 overweight 判定阈值 =
  `min(max_message_bytes, 生效堆/2)`（生效堆 = `heapLimitBytes` 显式值或缺省
  `server.js_heap_limit_bytes`，未限额时仅 `max_message_bytes`）——生产缺省 256MiB 堆 /
  128MiB 消息下 min 后仍是 128MiB，**缺省配置行为不变**；调小堆会同步收紧消息闸。
- **probe-worker 六腿（spec §5.1 验收补全）**：原四腿（roundtrip / budget / overweight 拒 /
  死后名额释放）之外补 **OOM 回收腿**（64MiB heap worker 逐笔小分配爬升 → near-heap-limit
  terminate → kind=oom → isolate 丢弃名额释放可再 spawn）与**主 loop 延迟腿**（worker 紧
  死循环独占线程 10s，探针 runtime 最大 tick 延迟 < 500ms）。`oj probe runtime` 探针共
  四个：`bundle` / `worker` / `budget` / `nodecompat`。
- fix(log)：日志时间戳时区对齐操作系统——tracing fmt 层从默认 UTC timer 换 `ChronoLocal`
  （`%Y-%m-%dT%H:%M:%S%.6f%:z`，本地时区 + 显式偏移，RFC3339 可解析）；此前与日志文件名/
  清理逻辑的 `chrono::Local` 自相矛盾（文件名本地、行内 UTC）。

## v0.1.149（未发布）

**engine worker 全量内置 P0（上游需求包 `oj-office/docs/18`，设计
`docs/superpowers/specs/2026-12-06-engine-inruntime-design.md`）**：

- `oj probe runtime` 能力探针子命令（REQ-U8）：探针名 `bundle` / `worker` / `budget`
  （无 `probe-` 前缀，实际 CLI 为 `oj probe runtime bundle` 等），逐项 pass/fail/量测值，
  迁移各阶段可独立验证。CI 契约冻结：退出码 0=全过 / 1=任一 fail /
  3=任一未豁免 skip（`--allow-missing <probe>` 豁免，clap 参数错误占 2）；`--format json` 时
  stdout 单行 `{"results":[{"probe","verdict","metrics","detail"}],"summary":{"pass","fail","skip"}}`。
  三探针全部裸跑（无 config/插件/后端，InMemory make，temp 目录合成输入）。
- **P0 交付面披露**：本版交付面为**探针与测试可用**——`WorkerManager` Rust API + JS 面
  （`Worker` 类与错误信封）经探针与单测验证；serve/exec 的 `work:` 装配接线在后续任务，
  当前 `oj serve` / `oj exec` 内 `new Worker` 抛 `worker plane not configured`（下方 API
  描述为 P0 冻结的目标形状，配置段 `work:` 在装配接线落地前不生效）。
- V8 worker isolate 通用执行体（REQ-U2）：JS `new Worker(spec, {heapLimitBytes?, budgetMs?})`，
  **拉取式消息**——`await w.post(msg, {budgetMs?, bytes?})` resolve 首条回报、`await w.recv()`
  拉后续缓冲、`w.terminate()`、`w.onerror` 死亡通告（无推送回调）。每个 Worker = 独立 OS 线程 +
  独立 isolate：per-isolate 堆上限（缺省 = `server.js_heap_limit_bytes`；<32MiB 拒绝，文案
  `worker heapLimitBytes below minimum (32MiB)`）+ 任务级预算超时回收 + 崩溃隔离（worker 内
  OOM/超时/panic 不触主进程，错误可取）。错误信封 `{error:true, kind, message, data?}`，
  kind ∈ handler/budget/oom/crashed/terminated/overweight/busy。处理深度 1（在途再 post →
  busy throw）。配置段 `work:`：`max_workers`（默认 2；超限 `worker limit reached (live=N,
  max=M)`）、`budget_ms`（默认 30000）、`max_message_bytes`（128MiB）、`max_slab_bytes`
  （256MiB）、`idle_ttl_secs`（300）。`max_message_bytes` 语义**双向**（工单载荷与回包同
  闸；回包超限首条以 kind=overweight 完成工单、后续回包向 worker 侧 postMessage 抛
  kind 信封）。per-post 预算：`w.post(msg, {budgetMs: N})` 覆盖该笔工单预算（非法值回落
  `budget_ms` 缺省）；`w.terminate()` 即时收敛——忙者（在跑脚本）跨线程 terminate 在跑
  isolate，不等预算边界，在途工单落 kind=terminated，空闲者维持 Die 唤醒；terminate 后
  同句柄 post/recv 报 kind=terminated（非 crashed）。`w.onerror` 只收死亡类
  （oom/crashed/terminated）；handler/busy/overweight 类只经 reject/throw 上抛。worker 侧
  `postMessage` 错误抛带 `.kind` / `.envelope` 的 Error（可按 kind 分流）。spec 不写扩展名
  （`.ts`/`.js` 双候选，dev/release 双形态
  零改写；写了扩展名则逐字解析）；worker 代码钉死构造时刻，热重载后重建 = `new Worker`。
  未配置 `work:` 面（如 oj exec 直连）时 `new Worker` 抛 `worker plane not configured`。
- 任务级看门狗预算（REQ-U6）：任务文件 `export const budgetMs = <毫秒>` 声明预算（可选；缺省
  仍池级 `tasks.pool.loop_body_timeout_ms`），只覆盖 loop_body 腿（teardown 保持池级帽值）；
  分钟级长任务不再被池级 5s 闸杀。
- 自包含 ESM bundle 约定（REQ-U1）：`bundles/` 目录在任务扫描与模块扫描全部遍历点整体排除
  （REQ-U1 资产位，勿放业务模块）；probe-bundle 实测 3MB 级单文件 ESM 冷加载 17-35ms
  （预算 <500ms，余量充足）。

## v0.1.148（2026-11-29）

**上游 REQ-G/REQ-H**（下游需求包 `oj-s3-browser/docs/upstream/`）+ 评审修复轮二遗留
测试根因修复：

- **REQ-H key 编码口径统一（方案 A：原始逻辑 key）**：s3 后端 `object_store` 面从
  `Path::from`（会对非 ASCII 与 `%` 再编码一次）改为 `Path::parse`（逐字存储）——
  修复 put/list 走 `object_store`、url/metadata 走签名面的**双口径分裂**（同一逻辑
  key 在两侧指向不同物理对象）。现在全部 blob API（put/get/del/list/metadata/url/
  copy/move/deleteBatch/multipart）统一接受并返回**原始逻辑 key**，物理 key = 标准
  单次百分号编码；`list` 的 `objects[].key`/`prefixes[]` 回原始 key。ASCII key 行为
  不变；v0.1.147 未发布，无存量迁移负担。
- **REQ-G 3.1 站点级 CSP 配置**：config 新键 `server.content_security_policy`
  （`connect_src_append: []` / `upgrade_insecure_requests: bool`）——静态站点送出
  HTML 时就地改写既有 `<meta http-equiv="Content-Security-Policy">`（connect-src
  追加去重、uir 按显式布尔增删，其余指令原样保留）；页面无 CSP meta 且需追加源时
  注入一条**只含 connect-src** 的新 meta（不发明 default-src）。默认未配置 = 零
  行为变化。
- **REQ-G 3.2 同源分片上传代理**：`PUT {base}/blob/{key}/part?uploadId=&partNumber=`
  ——宿主用已登记后端预签 part URL 并服务器侧转发字节（reqwest，禁重定向，体积
  上限同 `blob_upload_max` 档），回 `{etag}` 信封供 multipartComplete 收集。浏览器
  只打同源请求，绕开 CSP connect-src / CORS / 私网地址强制升级三类拦截。与直传
  PUT 的区分：必须同时带 `uploadId`+`partNumber` 查询参数（`.../part` 结尾的 key
  直传不受影响）。参数非法 → 400；后端无 multipart 预签（local）→ 501；转发失败
  → 502。
- **测试根因修复**：`rest.rs` 金样本测试的固定签名日期从进程级 `OnceLock` 改为
  `thread_local`——进程级静态会污染并行跑的 env-gated 真机腿（签名日期被冻结在
  20261128 → MinIO "Request has expired"，全量并行跑 s3 插件测试必现 4 连挂）。

## v0.1.147（2026-11-28，未打标签）

**上游 blob 能力面补齐**（下游需求包 `oj-s3-browser/docs/upstream/` REQ-A~F，
方案与评审记录 `docs/upstream-blob-capability-plan.md`）：

- **REQ-A 动态后端注册（P0）**：`blob.register/unregister/ping/listRegistered`——
  进程级租户作用域注册表（热更存活，`exec_sessions` 同款注入）；`secretRef`（`ENC[...]`）
  宿主 Rust 侧解封（明文 AK/SK 不回 JS）；SSRF 底线（loopback/链路本地/云 metadata
  恒拒，RFC1918 部署级 deny 开关）；动态 handle 收紧超时/重试（防坏端点占死 2-worker
  插件 runtime）；装配期门禁：租户启用时强制 `tenant.require_signed_claim=true`。
  config 新键：`blob.allow_dynamic_backends`（默认 false）/ `blob.max_dynamic_backends`
  （默认 20，per-tenant）/ `blob.dynamic_deny_private_endpoints`（默认 false）。
- **REQ-D 批量原语（P2）**：`blob.deleteBatch/copyBatch/moveBatch`——同序逐项结果、
  上限 1000、并发 clamp 1..8；deleteBatch 幂等（不存在 = ok:true，与 del 一致）；
  `blob:auth:`/`blob:net:` 类整批性错误中止余项并带已完成前缀计数；一次调用一个
  `BLOB_BATCH` 审计事件。
- **REQ-F 分片上传（P0）**：`uploadUrl({kind:"multipart"})` → `{uploadId}` +
  `uploadPartUrl`（逐 part 预签名，partNumber/uploadId 参与签名）+ `multipartParts`
  （断点续传）+ `multipartComplete`（partNumber 排序 + 200-Error-body 扫描）+
  `multipartAbort`（幂等 = 无未完成分片口径）+ `uploadLimits`（复用
  `server.blob_upload_max_bytes`，新增 `blob.upload_part_max_bytes` 默认 5GiB 咨询值）。
  s3 插件补签名 REST 面（SigV4 query auth 手写，金样本向量 + MinIO 真腿双验证）。
- **REQ-B 枚举（ABI 14）**：`blob.list`（prefix/delimiter/maxKeys 1..=1000/token 翻页/
  includeVersions）；local 目录游走（层级字典序；sidecar 仅 base 存在才滤，
  `.oj-tmp-upload-*` 恒滤）；token 不透明 base64 内嵌 (tenant,name) 身份（跨后端 =
  参数错误）；s3 ListObjectsV2 原生分页透传 + `?versions` 版本视图。
- **REQ-C 桶与元数据（ABI 14）**：`blob.buckets/bucketInfo/metadata/versions`——
  尽力而为 errors 逐项（bucketInfo 三探测；local metadata stat+sidecar，拿不到的
  不编造）；versions 未开版本/不存在 = `[]`；元数据不含任何 URL 字段。
- **REQ-E 带参预签名（ABI 14）**：`blob.url(key, {expiresIn?, disposition?, fileName?})`
  （整数 60..=604800 校验在宿主 op 层；local 带 opts 结构化 `not_supported` 不裸链
  冒充）+ `blob.urlCapabilities`（url_ex `{"kind":"caps"}` 槽内探测，Err 回落保守值）。
- **错误形状（统一口径）**：新面可预期失败 = op 信封 `{ok:false,error:{code,message}}`
  → JS `Error` 带 `.code`（message 带 `[blob.<code>]` 前缀）；错误类别前缀契约
  （`blob:notfound:` 等）分类在插件侧，宿主不猜字符串。
- **ABI 13 → 14**：BlobBackendVtable 尾部追加 list/buckets/bucket_info/metadata/
  versions/url_ex 六槽（op JSON 模式，后续演进不再 bump）。**宿主 + 插件同产物重编
  发布**（严格相等门禁拒绝混装；`cargo xtask build` 一键归置）。
- 需求包偏离裁决（回复稿要点）：分片接口修正（initiate 只回 uploadId——SigV4 协议
  纠错）；deleteBatch 幂等口径（验收改写）；versions 不存在 = `[]`（验收 5 胜出）；
  `bucket` opt 不支持（显式参数错误）；B6/F5/F2 内存与客户端断言改功能代理口径。
- 测试：blob_dynamic/blob_meta/blob_batch 单测 + s3 插件 XML/签名金样本（独立 python
  实现交叉验证）+ MinIO 真腿五条（multipart 全生命周期/分页折叠/元数据/url_ex/版本
  视图，`OJ_TEST_S3` / `OJ_TEST_S3_VER` env-gated）；既有 43 blob 单测 + 66 e2e 零回归。
- **真机冒烟（bin/oj serve + MinIO + HTTP 全链路）**：静态 put/get/meta/list/url(TTL+
  disposition)/limits/caps、动态 register(secretRef 宿主解封)/ping/dyn-put/dyn-get、
  12MiB 分片直传（客户端经预签名 URL 直传存储，逐字节一致）、repeat-complete 重试
  语义、batch-del 幂等、unregister 显式 not_found。捕获并修复 5 处**胶水层缺陷**（Rust
  单测/e2e 不覆盖、真机首次执行即暴露）：① `blobUnwrap` 缺 await（新 op 全 async，
  JSON.parse(Promise) 必炸——全部新 JS 方法 500）；② metadata/versions/bucketInfo 的
  JS↔Rust op 参数序相反；③ `ffi_err` 包层破坏插件错误类别前缀（ping 假阴性）；④
  `uploadUrl` 面kind `multipart` → 线协议 `multipart_initiate` 翻译缺失；⑤
  `multipartComplete` 的 `partNumber` → `part_number` 形状翻译缺失；另修 url_ex caps
  探测被 key 校验抢先（空占位 key）。
- **devkit 收敛**：新增独立单册 `docs/devkit/blob-guide.md`（v0.1.147 收敛稿——配置面/
  静态 JS 面/MinIO 部署/动态注册/枚举元数据/批量/分片/预签名/错误码表/陷阱/真机冒烟
  配方/验证矩阵）；api-manual「blob」节收敛为指针 + 速查表，SKILL blob 行加指针。

## v0.1.146（2026-11-24，未打标签）

**上游提案 `docs/upstream-proposal-no-restart-after-market-install.md` 方案 A（oj 侧）
落地——auth 段 restart_pending 键粒度化**：

- reloadConfig 的 `restart_pending` 对 `auth` 段从**整段**降为**键粒度**：仅
  `auth.anonymous_paths` 变化（新增/删改匿名端点）归 `applied`——匿名清单自
  v0.1.122 起随换代即时生效（宿主前置管线随影子装配 per-App 重建，swap 后即刻
  放行）；`jwt_secret` / `signing_method` / token 时长 / `cookie` 走 oj-auth 插件
  init 期冻结 cfg（热更复用 Backend 不重 init），**任一冻结键变化仍整段报
  pending**（混合变化 fail-closed，重启一次性生效）。剥离 anon 后剩余为空
  mapping 视同段缺席（缺席 = 全缺省，不算冻结键变化）。
- 效果：市场首装只给新模块接线 `anonymous_paths` 时不再产生 `restart_pending` →
  安装器可判 `done` 免重启。**新模块路由/模块注册本就随 reload 全量影子装配 +
  Router swap 即时生效**——提案 §4.B「路由表未重建」的前提在当前内核不成立，
  首装 partial 的真实根因只有 auth 段误标（提案文档已补落地状态节更正口径）。
- 测试：`diff_configs` auth 键粒度四腿（仅 anon → applied / 冻结键 → pending /
  混合 → pending / 段缺席 + 仅 anon → applied）。
- devkit 四件同步：api-manual §server 三清单 auth 键粒度段、sample/global.d.ts
  `ServerReloadResult` 注释、SKILL 陷阱一行、README。

**评审修复轮（/code-review high，v0.1.140→v0.1.146 全量复审，8 项全清）**：

- **diff_configs 冻结段补 `predict`**（important）：`predict` 段走装配期
  fail-fast + Backend 复用不重 init，属冻结段；此前热改授权/白名单被误标
  `applied`（实际不生效）。归 `restart_pending` 并补测试腿 ⑤。
- **WsHub room_state 身份键回收**（important）：`remove_conn` 此前只清
  `conn_bins`，`room_state` 中以 `<connId>`/`<connId>/…` 为键的条目永不释放
  （连接量大时慢性泄漏）；现随连接移除同键回收，非身份键仍归 close 钩子。
- **JDBC connect 钉死**（important）：桥的 `connect`/`disconnect` 移入专用
  单线程执行器，JVM 侧统一 `DriverManager.setLoginTimeout`（缺省 30s，env
  `OJ_JDBC_LOGIN_TIMEOUT_SECS`）；坏 DSN/不可达主机不再挂死 stdin 读线程拖垮
  全部会话；EOF 停机对执行器有界等待。Rust 侧 connect 前先取 generation 快照
  （防止连接期间插件重启致 handle 记到新代）。
- **JDBC 流取消哨兵**：流已被清理时 Java 报错统一带 `[OJ-JDBC-STREAM-GONE]`
  哨兵，Rust `stream_close` 按哨兵匹配（保留 legacy 文本回退），误报
  `stream_close failed` 消除。
- **DriverLoader 去重**：`ensureDriver` 按 driverClass `ENSURED` 集合去重，
  多 DSN 共享驱动时不再重复扫描/加载 jar。
- **kafka 测试去固定 sleep**：env-gated 腿 700ms 固定 sleep 改为 deadline
  有界轮询（CI 高负载不 flake）。
- **文档更正**：`ws.close` 无参映射 1000 正常关闭（JS 面 None 不可达）；
  `roomStateSet` 补身份键回收语义；api-manual §server 冻结段清单补
  `predict`；jdbc.md 补 connect 超时一节。

**评审修复轮二（/code-review xhigh，v0.1.140→HEAD 复审，10 项全清）**：

- **local blob list 前缀防穿越**（important）：`walk_local` 的 prefix 下降循环
  此前不拦 `.`/`..` 段，`blob.list({prefix:"../x"})` 可越出 blob root 列宿主
  目录；现下降前逐段拒绝（`blob.list: prefix ... contains a '.' or '..'
  segment`），local key 本就不允许这两类段（valid_key 同口径）。
- **s3 versions 精确 key 过滤**（important）：`?versions&prefix=key` 是前缀
  匹配，此前不过滤返回行，`blob.versions("a")` 混入 `"ab"`/`"a/old.txt"` 的
  版本；现按 `Key == key` 精确过滤（Version 与 DeleteMarker 同口径），解析
  抽为 `version_rows` 纯函数并补金样本单测。
- **local urlCapabilities 不再落静默兜底**（important）：`LocalBlob::url_ex`
  此前先验 key 后答 caps，探测占位空 key 必挂 → 回落全 false，把 local 真实
  的 `returnsUnauthenticatedLink:true` 吞成 false（客户端可能把免鉴权裸链当
  签名链接外发）；现 caps 探测先于 key 校验（与 s3 插件同口径）。
- **SSRF 守卫补非规范 IPv4 形态**（important）：`check_endpoint` 此前只认
  `IpAddr::parse` 的四段点分十进制，`127.1`/`0x7f000001`/`2130706433`/
  `0177.0.0.1` 被当域名放行，绕过 loopback 恒拒；现按 inet_aton(3) 语义归一
  （1~4 段、hex/octal/decimal、末段填剩余字节）后过同一套恒拒/deny 规则。
- **JDBC stream_cancel 移出读线程**（important）：未知 stream_id 的 5s 有界
  轮询此前内联在 stdin 读线程（cancel 与 close 竞争即触发），冻结全桥请求帧
  ——v0.1.147 connect/disconnect 同款事故形态；现与 connect/disconnect 共用
  单线程 executor 分发。
- **JDBC connect executor 生命周期随 serve**（测试 9 连败根因）：static
  executor 被首个 serve 的 EOF shutdown 毒化，同 JVM 后续 serve 的 connect/
  cancel 提交全被 RejectedExecutionException 拒绝（生产单 serve 不触发）。
  改为每次 serve 新建、EOF 收尾语义不变；测试驱动改双工 pacing（新
  `TestServe`：connect 响应落地再发后续帧——handle 由响应分配，blast 全帧
  是内联 connect 时代的化石，不代表生产时序）。jdbc-bridge 21/21 转绿。
- **blob 批量错误消息不再误剥首词**（nit）：`item_error` 此前无脑剥首个空白
  前 token，无前缀错误（local/旧插件）"permission denied" 变 "denied"；现仅
  当首 token 以 `blob:` 开头才剥类别前缀。
- **s3 includeVersions 跨后端 cursor 报错**（nit）：local 形游标此前被静默当
  「无 cursor」从头列（token 驱动客户端死循环翻页）；现与当前视图同口径报
  `blob:param: continuationToken does not belong to this backend`。
- **SSRF 重定向注释更正**（nit）：object_store 0.11 ClientOptions 无 redirect
  旋钮，数据面（get/put/list）仍跟随 reqwest 默认重定向——原注释声称的「插件
  动态 handle 重定向限制兜底」不实，更正为残留缺口说明（签名 REST 面已禁
  重定向；升级路径 = object_store 暴露 redirect policy 或自管 client）。
- **uploadUrl multipart 翻译按解析判定**（nit）：kind 翻译的守卫两操作数重复
  且子串匹配漏带空白的 `{"kind": "multipart"}`；现 parse JSON 后按
  `v["kind"] == "multipart"` 判定，非 multipart 的 opts 原文透传。
- **xtask 注释更正**（nit）：第一方插件数 11→12（db×2→db×3）。

## v0.1.145（2026-11-24，未打标签）

**REQ-PREDICT Phase 4：预测执行与合规网关（上游 UPSTREAM-REQS §3.2 五条验收对照；
devkit 四件已同步）**：

- 新 JS 全局 `predict.run({pql, dataScope, consent})`：宿主侧网关 `op_predict_run`
  三闸——① 引擎在位（收编注册表；缺席抛 `OJ_PREDICT_ENGINE`，能力缺席不静默降级）；
  ② dataScope 白名单 fail-closed（`predict.policy.allowed_sources`，精确串或
  `db:<库名>.*` 尾通配；任一越界整体拒绝 `OJ_PREDICT_SCOPE` + `e.data.violations`，
  绝不裁剪放行）；③ consent 授权表（`predict.policy.grants` 存在/未过期
  `not_after_ms` fail-closed/scopes 覆盖；不过抛 `OJ_PREDICT_CONSENT` +
  `e.data.reason`）。
- **审计全程留痕**（U-9 同一出口）：成功 PREDICT_AUDIT status=ok、超时/错误
  PREDICT_AUDIT、拒绝 PREDICT_DENY（reason=scope / consent.*）——`audit.query` 可查；
  detail 零凭据，PQL 原文不出审计（只出 sha256 前 12 hex）。
- **引擎轴收编**（`mgmt.axes` 同款机制）：`predict.axis`（缺省 "predict"）装配期从
  `axis()` 公开面移除、`ojInfo().generic_axes` 不含——引擎只可经 `predict.run` 触达
  （特权旁路封堵）。
- **有界执行 + 契约校验**：`predict.timeout_ms`（缺省 15000）tokio 超时；引擎须回显
  网关 ticket（`gt-…`），不回显 = 契约违例拒收；引擎错误消息剥 PQL 原文 + 300 字符
  截断脱敏。成功返回 `{result, trace:{id,status,engineMs,grantId,sources,ticket}}`。
- 新插件 **oj-predict**（泛型轴 `predict`，cdylib）：内置确定性 mock 预测引擎
  （sha256(pql) 播种线性趋势，同 pql 恒同值；无外呼、不触租户数据）——离线联调与
  部署冒烟用；外部引擎（KumoRFM 等）由部署侧按引擎契约自备泛型轴插件（
  `docs/plugins/predict.md`），平台不代猜外部 API。
- e2e 九腿（mini-predict echo 夹具）：ok 形状+ticket / scope 越界点名 / noGrant /
  expired / 300ms 超时 vs SLEEP5000（夹具异步 FFI——同步阻塞会拖死网关计时器）/
  PQL 脱敏 / axis 直连收编封堵 / ojInfo 不见 predict / PREDICT_DENY+PREDICT_AUDIT
  审计可查；核心校验核 14 用例 + 插件单测 6 用例。
- **合规边界成文**（`docs/plugins/predict.md`「合规边界」）：handler 自建 `fetch`
  外呼预测服务 = 绕过合规治理（出境必须走三闸）；v1 grants 是部署期静态治理非
  交互式 consent；dataScope 声明式（网关校验声明 ⊆ 白名单，不解析 PQL 验证取数
  一致）；平台 fetch 无出站白名单（独立需求）。交互式 consent 属上游 G2 合规面
  裁定，另立需求。
- **评审收口（四方评审：架构师 / 工程师 / 测试工程师 BDD 对照 / 合规 G2 专项，
  G2 初裁不通过 → 修复后复验）**：G2 must——`predict.axis` 与 `mgmt.axes` 重叠时
  引擎轴静默归 mgmt（`mgmt.call` 零三闸触达引擎 = 合规旁路）→ 装配期 fail-fast +
  三腿装配测试（重叠 / `timeout_ms: 0` / 跨插件同名轴双提供者）；payload 不可解析
  出口补审计（AUDIT denied reason=bad_payload，指纹取原始 payload）；文档-实现对齐
  四处（no_engine 审计形态实为 status=denied reason=no_engine、审计 detail 不落
  引擎消息文本、空 dataScope 恒过闸 1 成文、脱敏精确子串局限声明 + 引擎契约增
  「错误消息不得嵌入 PQL/请求数据」与 pql 非空）；e2e 补四腿（异步任务 panic 跨界
  收敛不挂死 / ticket_mismatch + missing_result 契约违例双分支 / bad_payload /
  引擎缺席「not assembled」独立站）+ 审计腿升级 status 字段级断言（denied/ok/
  timeout/error 分形全钉，timeout 误标 ok 抓得住）。
- **评审 nit 尾巴清零**（同版本内）：`grants` 重复 id 装配期 fail-fast（first-wins
  静默遮蔽）；`policy` 非空但无引擎 → 装配期 WARN；大小写不敏感撞 `predict.axis`
  的泛型轴（如 "Predict"）装配期 WARN（会落公开面）；e2e 补 maxRows 网关透传断言
  与 `scopes_insufficient` 拒绝腿（审计 DENY 计数 3→4）；mini-predict 夹具补空
  pql 拒绝（与生产 oj-predict 同语义，消除夹具-生产契约分叉）；**maxRows 透传
  断言抓到真缺陷并修复**——`DataScope.max_rows` 缺 `rename = "maxRows"`，handler
  传的 `maxRows` 恒被 serde 丢弃（None 透传引擎），本版内已修。并发 predict.run
  无串扰腿仍缺（nit，Arc 只读注册表风险低）——登记为已知尾巴。

## v0.1.144（2026-11-24，未打标签）

**REQ-A4 Phase 3：oj-db-jdbc 七方言覆盖（上游 UPSTREAM-REQS §3.1 五条验收对照；devkit
四件已同步）**：

- 七方言（Snowflake / Databricks / ClickHouse / Trino / Kyuubi / HeavyDB / DuckDB）经
  同一泛型 JDBC 桥接入——Java 侧零方言分支（DriverManager 按 URL 自路由），Rust 侧
  `vendor_of()` 诊断表 +7 臂（heavydb 收编旧前缀 mapd/omnisci；未知前缀原样透出），
  `db.dialect()` 恒 `"jdbc"` 门控语义不变（REQ-A4 验收第 4 条 sql_guard 约束正是靠这道门）。
- jar 分发链：`cargo xtask jdbc-drivers` 随包三件套（Trino 484 / ClickHouse 0.11.2
  **-all-dependencies** / Kyuubi 1.12.0 shaded，Apache-2.0，~45MB，幂等落位
  `<bin>/plugins/<triple>/jdbc/drivers/`，pinned 版本表单测钉死）；其余自备（体积/上游
  状态），`docs/plugins/jdbc.md` 新增七方言分发矩阵节（矩阵表 + 自备四步指引 + 一目录
  一版本 + HeavyDB 上游废弃声明）。
- 实测钉死跨厂差异（全部进测试与限制文档）：ClickHouse `-all` classifier 缺 slf4j →
  两驱动类实例化即 `NoClassDefFoundError`、DriverManager 报 `No suitable driver`（必须
  `-all-dependencies`）；DuckDB 全量内存无流式（`setFetchSize` 无效果）+ 约束冲突无
  SQLState 落 `internal` 兜底 + DDL 计数 -1（SUCCESS_NO_INFO）；Trino 懒连接（connect
  不开 TCP，网络证据落首个查询）。
- 测试腿：`e2e_duckdb.rs` 离线全链（零服务端——连接/参数化 insert/DECIMAL scale 分流/
  information_schema 元数据摄取（REQ-A4 验收第 1 条对照）/事务/stream 批边界/close）；
  `e2e_driver_smoke.rs` 随包三件套同目录单 JVM 驱动装载（核心断言 = 无 `No suitable
  driver`）+ HeavyDB env-gated 可选腿；xtask 版本表单测。
- 多实例一致性（验收第 5 条）与连通性探针（第 3 条）口径固化进 jdbc.md/场景 84：config
  声明式天然一致、`db.client.register` 进程内 StableState 各池同见、`select 1` 即探针。
- 评审收口（架构师/工程师/测试工程师三路 APPROVE-WITH-FIXES）：`vendor_of()` 接线进
  错误信封——所有 handle 级结构化错误 `data.vendor` 附方言族诊断名（连接错误按 URL、
  handle 错误随条目携带，e2e_duckdb 与 smoke 腿断言钉死）；smoke 腿补 Snowflake /
  Databricks env-gated 臂（无 jar 环境诚实 skip，文档登记「未实跑」不虚报覆盖）+
  逐方言错误累积一次报全（不再首败截断）+ 失败路径先清理临时目录再收敛；xtask 下载
  逐 jar 过 Maven `.sha1` 校验（残缺/篡改自动重下）+ curl 超时 + `--dir` 缺值显式
  报错；`drivers_dir` 缺省口径三处文档统一（相对 oj 进程 CWD 的 `drivers/`，建议显式
  绝对路径，下载落位 ≠ 运行期自动发现）；Trino 懒连接（connect 成功 ≠ 连通）登记进
  jdbc.md 限制表 / api-manual §13 / SKILL 陷阱速查。

## v0.1.143（2026-11-24，未打标签）

**REQ-PARSE Phase 2：平台 SQL 解析服务 `sql.parse`**（下游血缘采集/SQL 审计需求；devkit
四件已同步）：

- handler 新增全局 `sql.parse(sqlText, { dialect })`：同步返回
  `{dialect, tables, columns, ctes, lineage, ast}`——tables 恰为基表（CTE 名不混入，保留
  schema 与别名）、columns 为全量引用列（多源裸列诚实降级 `table:null`）、lineage 为输出列
  血缘（单层 CTE/派生子查询穿透，链式停在边界名，多源裸列 `sources:[]`）。
- 方言表 14 名（mysql/mariadb/postgresql/sqlite/snowflake/transactsql/trino/bigquery/
  hive/flinksql/db2/redshift/athena/noql）+ `pg`/`mssql` 别名（返回归一后名）；无魔法默认
  方言，缺失/未知抛 `reason:"dialect"` 且错误对象带 `supported` 全表。
- 预算与契约：输入 >1 MiB 在解析前拒绝（`reason:"budget"`）；单语句——多语句（`;` 分隔）
  `reason:"syntax"` + `statements` 计数；DDL（create/alter/drop）只出 tables，
  columns/lineage 恒空。
- 语法错误结构化：`OJ_SQL_PARSE` + `reason:"syntax"` + `location {start,end}×{offset,line,
  column}`，深嵌套等解析器内部失败同样收敛为结构化错误、runtime 存活。
- 实现：vendored node-sql-parser 5.4.0（Apache-2.0，`src/bridge/vendor_sql_parser.js`，头注
  记 tarball URL + npm integrity + 五步再 vendor 流程）经 deno_core lazy-ESM
  （`createLazyLoader`）内嵌进二进制——首次调用才编译进堆，冷启动零回归；血缘 walker
  `src/bridge/sql_parse_impl.js` 纯同步纯函数，无 op 无 I/O。
- 测试：`src/bridge/sql_parse_tests.rs` 22 条（契约面/血缘 golden/边界输入/预算/深嵌栈/幂等/
  注释透明/Unicode 标识符），mod_tests 增 7-bit ASCII 与内嵌源守卫。
- 评审收口（架构师/工程师/测试工程师三路）：自连接别名不再塌缩（`FROM emp a JOIN emp b`
  两条别名条目都进 tables、裸列诚实降级 null）；WITH 收集绑定语句级（子查询/CTE 体内的
  WITH 不泄漏进 `ctes`、不遮蔽同名基表）；三段限定列（`a.b.c`）不再登记幻影表；方言非
  字符串拒绝；walker 阶段栈耗尽收敛为 `engine`（结构化，进程不受影响）；`SELECT *` 契约
  钉为 `output.column:"*"`。

## v0.1.142（2026-11-24，未打标签）

**REQ-HNSW Phase 1：数据命令按 `manifest.yaml` 的 `db:` 绑定路由到命名连接**（下游
oj-wiki-docs 平台能力需求；devkit 四件已同步，`--db` 语义变更是用户可见变更）：

- `oj migrate` / `--with-seed` / `oj test fixture` / `oj schema diff` 逐组落库：每模块的
  迁移、schema 收敛、baseline、seed、fixtures、对账落到其 `db:` 绑定的 config `db:` 段
  profile（无绑定 = default）。多库项目一条命令全覆盖，收尾按组打印 `→ db "<name>"`。
- `--db <name>` 语义收窄为**过滤器**：只跑绑定到该库的模块；已声明但无绑定模块报
  `--db "x" 无绑定模块`，不再把全部模块灌进指定库；未声明库名照旧 fail-fast 并列出可用键。
- 模块绑定库未在 config `db:` 段声明 → 装配期 fail-fast，点名模块与库名，绝不静默回落 default。
- **已知缺口**：`server.migrate_on_start` 启动门禁（dev auto / release verify）与启动期
  seed 重放仍只作用 default 库、不读 `db:` 绑定——绑定模块在 serve 前需先跑一次
  `oj migrate`；启动门禁的绑定路由在后续版本跟进（SKILL.md 陷阱速查已登记）。
- 测试：双 sqlite 命名库夹具新增路由/失败语义用例 11 条（含跨组部分失败、reconcile 路由、
  baseline/seed/fixture 落库点、dist 产物 manifest 形态固化）。

**代码评审（v0.1.138..v0.1.141，high）三项修复**（无 ABI / JS API 变化，仅行为纠正）：

- **`ws.rooms_cluster` boot 探针改为周期性重发**（`src/bridge/relay.rs`）：
  旧实现订阅后只发一次探针帧，kafka 显式组 group-join / rabbit 队列绑定期间首帧被
  丢弃会让健康 broker 上的启动被偶发误拒。现 `Probe::wait(&relay, timeout)` 每 250ms
  重发 nonce 直到自回声或预算耗尽；回归用例模拟「首帧丢弃」验证重发补发成功。
- **`ws.rooms_cluster` KV 门禁改判真实后端**（`oj/src/app.rs`）：
  旧门禁拿 `registries.kv.is_some()`（插件加载态）当分布式 KV 判据——插件在位但
  `cfg.redis` 未配目标 profile 时 `connect_kv` 实际回落 InMemoryKV，跨实例锁/CAS
  假成功。现判据为 `kv_is_distributed(cfg, redis_key)` = 目标 redis profile 确已配置；
  回归用例覆盖空 redis / 选错 profile 两种假集群形态。
- **JDBC 错误脱敏覆盖含 `/` 的密码**（`plugins/oj-db-jdbc`，插件 version
  `0.1.141` → `0.1.142`）：旧 `redact()` 见 `/` 即停，`jdbc:mysql://user:p/ass@host/db`
  的密码 `p/ass` 原样泄漏进日志/HTTP 响应。现扫到分隔符取最后一个 `@`，仅当
  `@` 前段含 `:`（user:password 形态）才脱敏——含 `/` 或 `@` 的密码整段进 `***`，
  同时保留 `a://b/c@d` 这类「路径先于 @」的原样语义。

## v0.1.141（2026-11-20）

**泛型 JDBC 插件 `oj-db-jdbc`——`jdbc:` DSN 接达梦/金仓/Oracle/H2 等企业库**，
宿主唯一改动是一行 `db.import` 门控补漏（`require_known_dialect`，此前未知方言
会在 detached import 任务内 panic 卡死 Running 态，现与其余生成 SQL 路径对齐报
结构化 `OJ_DB_UNSUPPORTED`）。设计：
`docs/superpowers/specs/2026-11-20-jdbc-generic-plugin-design.md`，
交付手册：`docs/plugins/jdbc.md`。

- **sidecar 架构**：cdylib 插件首次请求惰性 spawn Java 桥进程（Java 11+，
  `java_bin` → `JAVA_HOME` → `PATH` 解析），stdin/stdout NDJSON 帧协议、stderr
  常驻 drain（防 64KB 管道楔死）、行长 64 MiB 上限、hello 协议严格相等
  （`.so` 与桥 jar 版本锁死，升级须整目录同换）。不选 JNI in-process：
  崩溃域/信号处理器冲突/libjvm 耦合，sidecar 全维度胜出。
- **DSN 两形态**：裸 JDBC URL 或 `jdbc:{json}` 信封（`props` 全量上送、
  `driver_class` 逃生舱、`password: {"$env":...}` 运行时降级）；凭据范式 =
  **config 静态 DSN 整串 `oj secret seal`**（信封内嵌 `ENC[...]` 不解密，
  醒目框进 jdbc.md/SKILL 陷阱表）。厂商驱动 jar 投放插件 `jdbc/drivers/`
  目录（drop-in，需重启——URLClassLoader 不可热替换；v1 单部署单厂商，
  多厂商按厂商起多实例）。
- **方言与门控**：`db.dialect()` 恒 `"jdbc"`，能力串
  `placeholder_q + id_two_step + stream + cancel`；构造器/`listTables`/`nextSeq`/
  migrate/seed/`db.import` 在 jdbc 后端结构化 `OJ_DB_UNSUPPORTED`（`e.data.capability`
  点名），正面路径 = 裸 `db.query`/`db.exec`（`?` 直通）+ `db.stream` +
  `db.export`（走流式泵，不受 known-dialect 门控，照常可用）。
- **类型映射**（golden fixture 双向钉死）：DECIMAL/NUMERIC 按 `getScale()` 分流
  （scale>0 → string 保精度；scale==0 → 整数族——达梦把 INT 上报 NUMERIC，不判
  scale 整数列全变 string）；整数统一 `getBigDecimal` 判幅值（`$oj$i64`/`$oj$u64`
  标记与 mysql 插件对齐）；null → `setNull(Types.VARCHAR)`（Oracle/达梦拒
  `Types.NULL`）；TIME 单列 `getTime`；TZ 列 `OffsetDateTime` 保 offset；
  BLOB → `"$blob:<base64>"` cellenv 信封；LOB 单列 16 MiB 上限结构化报错。
- **错误面**：SQLState class 表镜像 oj-db-mysql（08/23/40/42/53/57 + 0A→
  unsupported），厂商码/
  NULL SQLState 绝不硬套 MySQL 表后静默误判 retryable——直接 internal，
  `vendor_code` 原样透传；连接串凭据 `://***@` 脱敏；connect 失败附 stderr
  尾部 20 行。
- **实测边界（达梦 DM8 / Dm8JdbcDriver18 8.1.1.49 远程 e2e 主腿 1.8s 全绿）**：
  支持 LIMIT/OFFSET、OFFSET FETCH、TOP、MERGE INTO、序列、IDENTITY、@@IDENTITY、
  TRUNCATE；**不支持** INSERT IGNORE / ON DUPLICATE KEY UPDATE / RETURNING；
  `''` 原样保留不吞 NULL；CASE_SENSITIVE=1 引号/未引是不同对象；多行 values
  组数必须与参数个数同构（否则「序列号无效」）；mid-fetch stream cancel 在该驱动
  结构性不可达（接受、无效果，诚实登记）。金仓可选腿 env-gated 就绪即跑。
- **xtask/CI**：第一方插件清单纳入 `oj-db-jdbc`，归置桥 jar 到
  `bin/plugins/<triple>/jdbc/`（drivers/ 空投目录 + README），`--check` 缺 jar
  预检报错点名修法；plugin-matrix/release 加 Java 腿（setup-java 21 + gradle
  缓存；Windows 腿受 Rust 假 java 夹具保护，三平台可测）。Oracle 不在 v1 验证
  范围（协议通用，接入路径与达梦同形）。
- **sample**：`sample/src/dm/query/api.ts` 达梦参数查询样例（env-gated，
  `db.dm` 未配置如实 500 不静默）+ `sample/config.yaml` 配方注释。
- **文档**：`docs/plugins/jdbc.md` 新建（checklist/十分钟 H2 开箱全程/ENC 范式
  醒目框/错误排障表/限制节含多实例配方与 .so+jar 锁死须知/db.export 正面说明/
  达梦实测边界表）；devkit 四件套逐条对齐（api-manual 能力表 jdbc 列 + §13
  限制表 jdbc 行、SKILL 陷阱表四行、scenarios 场景 82、README 版本同步）+
  `sample/global.d.ts` 同源校验不变。

## v0.1.140（2026-11-18，未打标签）

**WS 五钩子与房间跨实例中继（REF-02 / REF-04 / REQ-02a）**——下游第二轮 issue
承接，无 ABI 变更：

- **`upgrade()` 握手期钩子（REQ-02a，v0.1.140）**：WS 生命周期扩为五钩子
  `upgrade` / `connection` / `message` / `close` / `error`。`upgrade()` 在 101 之前
  经帧池运行，拿到携带 query / headers / user 的 GET RequestInfo——鉴权、ACL、
  租户校验写这里。`json.fail(status, msg)` 即拒绝握手：客户端拿到该 HTTP 状态响应
  （无 101），msg 透传；`json.ok` 或**钩子缺席 = 放行**（既有模块行为零变化），
  返回值被忽略。钩子抛错 → 403。e2e：403 无 101 / 101 照常 + connection 触发。
- **`ws.close(code, reason)` 应用保留关闭码（REQ-02a，v0.1.140）**：只放行
  `1000` 与 `4000-4999`（RFC 6455 应用区间；协议保留码 1xxx/2xxx/3xxx 一律拒绝，
  reason ≤123 字节），错误文案指明可用区间。message/close 钩子内调用后，服务端向
  客户端发显式 Close 帧（axum `CloseFrame`），并抑制尾随空 Close。e2e：
  `ws.close(4403, "revoked")` → 客户端收到 opcode 0x8 + code 4403 + reason。
- **房间跨实例中继 `ws.rooms_cluster`（REF-04，v0.1.140）**：`ws:` 配置段新增
  `rooms_cluster: bool`（默认 false）。开启后 `ws.broadcast` 本地先行、再经
  `ws-relay` topic（kafka 物理 topic = `<topic_prefix>ws-relay`）扇出到其他实例，
  **模块代码零改动**。装配三道防线：① 双门禁——broker 必须是 kafka/rabbitmq、
  kv 必须是 redis 插件（进程内 Bus / InMemoryKV 的「假集群」启动即拒，错误文案
  点名修法；broker 外置却没开旗 → WARN）；② boot 自回声探针（probe room 打nonce
  回环，10s 不见自回声 fail-fast 退出——broker 不可达/权限/消费未跑三悬崖全覆盖，
  零 ABI 依赖）；③ 中继循环丢弃 `inst == self` 帧。信封
  `{"room","inst","t":"t"|"b","d"}`（二进制 base64），**无 seq**——跨实例定序/去重
  由上层协同库负责。单元：双实例扇出一次 / 二进制无损 / 自回声探针。
- **`ws.roomState` 房间态镜像 + `sess.binSet/binGet` 连接态（REF-02，v0.1.140）**：
  `ws.roomStateSet/Get/Del(room, key, bytes)` 房间域二进制态（awareness 聚合），
  **按 `<connId>` 键入防多客户端 LWW 互踩**；`sess.binSet/binGet(key, bytes)` 连接域
  二进制态（Yjs awareness / 会话二进制），不经 JSON 序列化、断连自动释放；值帽均
  1 MiB（超出报错指向 blob/kv）。`sess` 增 `id` 只读属性（进程内自增连接标识）。
- **bus kafka 臂手动 commit（v0.1.140）**：`enable.auto.commit=false`，投递成功
  后按 offset+1 异步提交——崩溃窗口从丢帧变为重复投递，**消费侧逻辑必须幂等**
  （CRDT applyUpdate 天然幂等）。插件 `oj-bus-kafka` bump 0.1.2（行为变更）。
- devkit 四件套 + `sample/global.d.ts` 同步：api-manual §ws.ts 五钩子契约 /
  ws.close 行 / roomState 三行 + rooms_cluster 段 / sess binSet·binGet / §10 ws
  配置块 / §13 两行（假集群门禁、手动 commit 幂等）；scenarios 场景 81；SKILL
  四行陷阱；README 三行能力摘要。

## v0.1.139（2026-11-18，未打标签）

**fix(devkit)：bus.subscribe 显式消费组 + 类型/契约修正**——下游第二轮 issue
（DEVKIT-DRIFT / REQ-CAP-05a）快修，无 ABI 变更：

- `bus.subscribe(topic, opts?)` 增可选 `{ group }`（v0.1.139）：分布式 broker 显式消费组——
  **kafka 臂**覆盖 `group.id` 并置 `auto.offset.reset=latest`（同组跨实例分摊消费：一个事件
  恰一个实例处理）；缺省/空串 = 插件缺省（cfg `broker.group`，offset 维持 earliest）。
  **进程内总线与 rabbitmq 臂忽略 group**（订阅即进程本地广播 / 匿名排他队列天然广播）。
  既有约束不变：`bus.subscribe` 仅 WS 生命周期钩子内可用，HTTP 路径报错。core trait
  `EventBroker::subscribe` 增 `group` 形参（core 内部接口，非 ABI；进程内实现忽略）。
- `ws.send`/`ws.broadcast` 类型声明补 `| ArrayBuffer`（global.d.ts 滞后于 runtime——
  ArrayBuffer 自 v0.1.16 就收，bootstrap 显式转 Uint8Array 走 Binary 帧）。
- 场景 79 增**读者并发契约**（REQ-CAP-05a）：tx2 删除谓词成文双条件
  `seq <= 本快照.upto_seq AND created_at < now() - 宽限`（宽限 > 读者读窗口）+「永不删
  高于自己 upto_seq 的行」；读者按 seq 升序分页、缺口/快照推进即重读快照重放
  （applyUpdate 幂等兜重复）。三方言 env-gated 用例钉住：sqlite 常驻腿 +
  `OJ_TEST_PG`/`OJ_TEST_MYSQL` 真库腿（宽限下行存留重建无损 / 无宽限必然出洞负对照 /
  高于 upto_seq 恒幸存）。
- api-manual §13 增两行：「db.tx 无隔离级别控制」（明示不支持——跨方言并发一致读用
  方言无关契约兜底，不赌 RR）、「两阶段压实 tx2 删除边界」；场景 80（跨实例任务分摊
  `bus.subscribe(topic,{group})`，kafka 臂分摊 vs 广播、latest/earliest 语义）；
  SKILL 陷阱表增 group 判型一行。
- release：npm 发布后置信轮询 8 次/~5 分钟 → 20 次/~18 分钟（v0.1.138 发布成功但传播
  超窗，置信腿假红——GitHub Release 与 npm 四包实际全部就绪，本机 `npm i` 冒烟通过）。

## v0.1.138（2026-11-17，tag v0.1.138）

**feat(kv)：KV 原子原语与租约锁（ABI 13）**——协作后端（快照压实单飞、更新日志去重、
锁句柄）的底层协调原语；`kv` 与 `redis` 同面：

- `kv.cas(key, expected|null, value|null, ttlSec?)`：原子比较写——`expected=null` 表
  「键不存在才写」（此时 `value=null` 为幂等 noop），`value=null` 表「匹配则删除」
  （解锁原语），值不匹配返回 `false` 且不写；真 Redis 走单条 EVAL Lua（无 get→set 竞态
  窗口），内存 KV 单写锁内完成（**过期判定时刻取自写锁内**——锁外取 now + 锁上排队会以
  陈旧 now 误判未过期产生双持有者）。
- `kv.setNX(key, value, ttlSec?)`：原子占位（`SET NX EX`）；`kv.getSet(key, value,
  ttlSec?)`：原子换写返回旧值（`SET … GET`——GETSET 自 6.2 废弃不用）。
- `kv.lock(key, { ttlSec, retry: { tries, delayMs } })`：JS 糖（零 vtable 槽）——随机
  token 经 `setNX` 占位，`unlock()` = token 匹配才删（不误删他人锁），`extend()` = 同值
  续租；**unlock/extend 返回 `false` 即租约已失，调用方必须放弃所守护的工作**（正确性靠
  提交点 CAS fencing，锁只是吞吐优化）；获取失败抛错，重试间隔经 `tasks.sleep`（本
  runtime 无 timer 全局）。
- **内存 KV 下四者进程本地**：多实例部署下 `kv.lock` 会各自成功（假单飞）——跨实例协调
  必须配 `redis.default`（api-manual §13 限制表新行 + SKILL 陷阱两行 + scenarios 场景 79
  「压实单飞 + CAS fencing」范式 + `sample/global.d.ts` 类型同步）。

**feat(ffi)：ABI 12→13**——KVStoreVtable 增 `cas/setnx/get_set` 三槽（ttl_secs=0 表无
TTL；可空参数走新 `ROption<T>`）；EventBrokerVtable.subscribe 增 `group` 参（空串 =
插件缺省语义）。宿主 + 插件同产物重编发布；**第三方 kv/bus 插件二进制须按 ABI 13 重编**
（`oj-plugin-ffi` 0.1.4，严格相等门禁）。旧 bin/ 产物会被门禁按设计拒载
（`plugin ABI mismatch: plugin=12 host=13`）——重新整体拷贝 `bin/`。

**refactor(plugins)：FFI 跳板泛型化 + bus 订阅分组**：

- oj-kv-redis 0.1.1：`kv_call` 泛型跳板统一七处 vtable 方法样板（原每方法一套
  `catch_future + state + spawn_ffi_future`）；cas/setnx/get_set 三实现。
- oj-bus-kafka 0.1.1：`subscribe` 接受显式 group——按订阅建消费者（group.id 覆盖 +
  `auto.offset.reset=latest`，供「每实例广播扇出」类订阅不回放历史、不与同组多实例抢
  消费）；缺省组维持 earliest 既有语义零变化。
- oj-bus-rabbitmq 0.1.1：订阅签名对齐（group 为文档化 no-op——匿名排他队列天然
  per-subscriber 广播）。
- mini-kv / mini-legacy 夹具 vtable 同形。

## v0.1.137（2026-11-13，tag v0.1.137）

- **fix(sample)：/auth/obo 吊销回判恢复同步点查**——v0.1.136 评审 #10 误删 handler 内「登记行存在」
  检查（前提「行永不删」不成立：revoke = 物理删行，行即吊销真相源）；而 admit ② 门 SvcGate
  正缓存有 30s 吊销滞后（/mcp 在途平滑，设计内）——删行后窗口内 OBO 请求穿透到 handler，
  被停用检查抢先返回 40313，CI `mcp_e2e_obo_full_matrix` 吊销腿红。现恢复 handler 同步点查：
  revoke 立即 40311（spec Task 6 契约），仅 1 次 PK 点查；admit 的 30s 滞后语义对
  /mcp、/rpc 直连面不变。

## v0.1.136（2026-11-13，tag v0.1.136）

code review（v0.1.132 起）确认发现全量收口——MCP 两线一致簇已于 v0.1.135
落地，本版修完其余全部：dispatch 换代、svc 门、sample 凭据面、bridge 护栏。

- **fix（dispatch 槽可换代，#1）**：`DispatchSlot` 由 `OnceLock` 改为
  `RwLock<Option<DispatchHook>>`（install 覆盖语义）——backend 复用路径
  （热更每代重新 `app_with_exec`）此前 `let _ = set` 丢弃 gen-2 的 hook，
  bridge.call 永绑 gen-1 路由表/管线；换代 install 后即刻命中当前代，
  裸嵌入式不装配仍 fail-closed（`dispatch not available`）。
- **fix（dispatch 请求体上限，S2）**：`bridge.call` 请求体 64 MiB 封顶
  （超限抛 `bridge.call: request body exceeds the 64 MiB dispatch cap`）——
  进程内 dispatch 是 HTTP/插件之外的第三条入站通路，不得成为绕开入站
  413 的无限大旁路（响应侧本就有 64 MiB 缓冲上限）。
- **fix（dispatch 虚拟端点方法协商，#12/S3）**：bridge.call 打保留端点
  （`{base}/health`/`plugins`/`mcp`/`rpc`）方法不匹配回 **405 + `Allow`
  头**（此前 404，客户端无法区分「无此路由」与「方法错了」）；HEAD 按
  GET 语义派发、响应体清空（与 HTTP 面一致）。
- **fix（SvcGate 负窗不打全表，#5）**：伪造/未知 jti 的 2s 全局负缓存窗
  从「窗内一律拒不打库」细化为「窗内抑**全量扫描**、miss 走 **PK 点查**
  （`WHERE jti = ?`/`$1`，方言感知占位符装配期注入，Rust 侧再核 jti 等值）」
  ——探测流量不再放大全表扫，窗内新签发 jti 即时可见（消 v0.1.132 起
  「新 bearer 最长拖 2s」的 shortcut）；并发 miss 经 `refresh_lock` 双检
  单飞（全窗至多一次全表扫）。
- **fix（routed tools/list 元工具直答，#13）**：serve 的 `tools/list` 在
  routed 模式下不再先算全量业务目录再裁剪——检测 ExposeMode::Routed 直接
  返回两个元工具定义；元工具检索的可见集计算抽 `shown_tools` 单点。
- **fix（bootstrap fetch 回环护栏完备，#2/#9）**：内部派发池线程的
  loopback fetch 拦截：input 归一化支持 `URL` 对象/`Request`（此前只认
  字符串，传对象即漏拦）；主机名匹配补 IPv6 本机全形（`::1`、
  `0:0:0:0:0:0:0:1`、`::ffff:127.0.0.1`）；`Response.arrayBuffer()`
  fallback 按 `byteOffset/byteLength` 切片（此前共享底层 buffer 导致
  前导字节污染）。
- **fix（sample svc 凭据面，#4/#6/#10/S4/S5）**：① `/system/service-token/current`
  只认**当前 active** bearer（jti 字节级比对，宽限中的旧 bearer 也 40311
  `bearer superseded`）——被轮换掉的凭据无权读出新令牌（防泄漏旧凭据
  换新票）；恢复路径 = 共享存储里 rotator 回写的最新 token；② admin 签发
  `POST /admin/service-token/` 同名再签改为「插新 active + 条件驱旧」同事务
  （此前 supersedes-then-insert，并发双 POST 可落两行 active）——顺序双
  POST 收敛恰一行 active，语义等价手动 rotate（24h 宽限照常）；③
  `/auth/obo` 删除与 dispatch 门重复的行存在性预检（jti 门是唯一事实源，
  双查会把宽限语义切成两段）；④ admin list 的 `grace_until`/`expires_at`
  按 Number 强转且保留 NULL（此前字符串直出，比较语义漂移）。
- **docs（devkit 同步）**：api-manual §14 svc 表/可见性段、§13
  bridge.call/svc 边界行、scenarios 场景 77 恢复接法、SKILL.md 陷阱三行
  （/current 只认 active bearer、409 后重读共享存储、负窗点查化）、README
  索引逐条对齐。

## v0.1.135（2026-11-13，未打标签）

MCP 元工具保留名由**前缀判定收窄为精确名判定**（上游需求
`docs/migration/oj-requirement-mcp-reserved-prefix.md` §5 方案 A+B）——解
v0.1.134 上「模块名以 oj 开头（如 `oj-market`）的站点启用 MCP 即整站拒启」的
阻塞（模板工程默认 `mcp.enabled: true` + 内建 `oj-market` 开箱即拒启）。

- **fix（MCP 保留名精确化）**：启动 fail-fast 与 `oj mcp` codegen 扫描只拦
  净化名**恰好等于** `oj_search_tools` / `oj_list_groups` 的 tool；`oj_` 前缀
  本身不再有特殊含义。call 面元工具分发短路（serve `call_tool` 与线路 A shim）
  同步收窄为精确名——`oj_market_*` 等业务 tool 直呼不再被元工具分发劫持
  （此前即使放行也无法调用，会被 -32601）。安全性不变：元工具是两个固定名字，
  精确匹配已完全阻止仿冒劫持；派生 operationId 恒带 `_<method>` 后缀，精确撞名
  仅可能来自未来的 operationId 覆盖能力。
- **fix（校验收窄到实际暴露集，方案 B）**：装配期保留名扫描先经
  `server.mcp.modules` 白名单裁剪（与请求期 `tools_for` 同一份共享实现
  `serve::mcp::apply_modules_filter`，由 mcp_http 上移至共享核心）——被白名单
  排除的模块不参与校验（不暴露就不该阻断启动；v0.1.134 上 `modules: [home]`
  不豁免的实测反例即此修复）。
- **fix（MCP 两线一致簇，code review 收口）**：`oj mcp` codegen 与 serve 的
  分裂逐条对齐——① codegen 生成期应用 `server.mcp.modules` 白名单（此前产物
  DISPATCH 含全量模块，配置的暴露限制被静默放大），保留名检查也在裁剪后集合
  上跑（与装配扫描同口径，不得一边放行一边拒）；② `oj_search_tools` 空 query
  两线同拒 -32602（空串是任意串子串，不拦则 routed 模式一次 call 拉平全目录、
  不枚举设计形同虚设）；③ limit 解析对齐：仅 JSON 整数参与钳制（`3.5`/`"5"`
  按缺省 10，此前 shim `Math.trunc`/`+"5"` 与 serve `as_i64` 行为漂移）；
  ④ 命中日志 group 字段对齐 Rust Debug 形 `Some("x")`/`None`、limit 记钳后值
  （离线聚合单一解析器）；⑤ 元工具名单单源化：shim 拦截/分发经 `isMetaName`
  从注入的 `META` 派生（与 serve `meta_tool_defs` 同源），新增元工具不再要求
  模板同步改三处硬编码名。
- **docs（devkit 同步）**：api-manual §14 保留名条目、scenarios 坑表、SKILL.md
  陷阱速查（新增「卡在 0.1.134」一行）、README 版本索引逐条对齐。

## v0.1.134（2026-11-13，tag v0.1.134）

MCP 工具分组（L1）与检索路由（L2）落地——方案市场膨胀后的上下文压缩
与按解决方案模块分组（设计稿 `docs/superpowers/specs/2026-11-12-mcp-tool-grouping-routing-design.md`，
smart-router/warden 业界调研基座）。

- **feat（MCP expose 三态 + `oj_` 保留名 fail-fast）**：`server.mcp.expose`
  （flat/grouped/routed，serde lowercase）+ `oj mcp --expose` 覆盖；启动装配与
  `oj mcp` 双路扫描——业务 tool 净化名撞 `oj_` 前缀**启动即拒**（潜在破坏性：
  既有撞名部署将从「静默可跑」变「fail-fast」，报错列 sanitized name +
  operationId + method + oa_path 便于改名）。**爆炸半径收窄（评审收口）**：
  扫描只升级保留名碰撞——catalog 生成失败的挂载不拒启（warn 留痕，该挂载
  /mcp 维持请求期 -32603 的既有行为，REST 不受影响）。
- **feat（L1 grouped）**：`tools/list` 在 `_meta["com.only-js.groups"]` 扩展位
  带分组面（`[{name, tool_count}]` 首次出现序；**不在 result 顶层加键**——严格
  客户端 FAIL_ON_UNKNOWN 安全；groups 与 tools 同一**展示裁剪后**集合，分组信息
  不放大暴露面；flat 响应字节不变）。
- **feat（L2 routed）**：`tools/list` 只回两个元工具 `oj_search_tools` /
  `oj_list_groups`（META 定义与 serve::mcp::meta_tool_defs 单一来源）；检索在
  **展示裁剪后**集合上跑（无权≡不存在，命中/无命中/未授权**同形状**防探测——
  口径：隐藏上下文占用，非工具存在性）；score=name 2/description 1/group 1
  大小写不敏感子串，score desc + name asc，limit 缺省 10 钳 50，match 项带
  name/description/inputSchema/group/annotations（destructiveHint 透传不丢）；
  `oj_*` 在 tools_for **之前**短路（catalog 生成错误不得误报 -32601），未知
  `oj_` 名归 -32601。**已知限制（客户端策略差异，spec 允许 call 名不在
  list 内）**：只认 list 白名单的客户端在 routed 下看不到业务工具——
  warden/Codex 先例，调用面业务直呼不变（e2e 钉）。
- **feat（线路 A `oj mcp` 同形落地）**：模板 `EXPOSE/GROUPS/META` 注入，本地
  `searchTools` 与 Rust `search_tools` **共享一致性向量**钉语义
  （`serve/src/fixtures/mcp_search_vectors.json`，Rust include_str! + node stdio
  向量腿双实现同钉）；callTool `oj_` 拦截先于 DISPATCH；元结果封装
  content+structuredContent 与线路 B 同形状。**已知分歧**：线路 A 静态快照无
  per-request user，分组/检索面聚合**全量** tools（act/scopes 仍在执行侧
  admit 拦，仅分组统计预可见——名称/计数级）。
- **feat（MCP search 命中率日志）**：每次检索记 INFO——
  `mcp search: query=.. group=.. limit=.. returned=.. zero=.. elapsed_ms=..`
  （serve tracing；线路 A JS shim 走 stderr 同字段）——零命中与耗时突增是
  后续排序/索引优化信号源。
- **feat（/mcp、/rpc 响应 cache-control: no-store）**：tools/list 按凭据裁剪，
  防中介缓存把甲的可见集回给乙（评审 minor；两端点共用漏斗统一加）。
- **test**：serve 检索单测 6 例（排名/分组过滤/limit 钳/annotations 透传/裁剪
  集防泄漏/日志格式）+ 共享向量 6 例 + e2e 三模式闭环（flat 回归、grouped
  _meta、routed 元工具/直呼/未知 oj_、fail-closed×routed、stdio 向量腿）。

## v0.1.133（2026-11-12，未打标签）

R6 评审发现收口（外部 review 三条，详见 `docs/upstream-proposals.md` R6
「评审发现收口」段）：并发 rotate 竞态栅栏、SvcGate 伪造 jti 负缓存、
devkit 明文落库口径纠正。

- **fix（sample：rotate 并发竞态，评审发现收口）**：旧实现「SELECT 校验 +
  无条件 UPDATE」非原子，两个并发 rotate 持同一 active bearer 可各插一行
  active（409 护栏只兜宽限重试）。改**条件 UPDATE 栅栏**（`WHERE jti=? AND
  (status IS NULL OR status='active')` 按影响行数判胜负）——行锁串行化后到者
  命中 0 行 → 同一 409，「同一 name 至多一行 active」不再依赖时序；
  `current` 的 created_at 同秒平局补 jti 字典序 tie-break，排序确定性。
- **fix（serve：SvcGate 负缓存，评审发现收口）**：miss 穿透对「查无结果」同样
  触发重查——伪造 svc bearer 可每请求真查一次全表。穿透仍 miss 的 jti 记
  **2s 负缓存**，窗内直接 fail-closed 不打库；正缓存 TTL 与「新签发即时可见」
  语义不变（shortcut：窗内新签发 jti 最长拖 2s，128bit 随机 jti 先探后签的
  概率可忽略）。
- **docs（devkit：mcp-bot-guide 明文落库口径纠正，评审发现收口）**：3.2 节
  「落库只存 jti」是 R6 前陈旧表述——v0.1.132 起 `oj_svc_token.token` 落明文
  （current 跨重启恢复面），整表即凭据、库导出/备份须按凭据物料管控；同期
  3.4 节补原生 rotate 指针、jti 核销段补负缓存语义。

## v0.1.132（2026-11-12，未打标签）

上游需求 R6：Service Credential 原生自动轮换。svc bearer（90d 定长 JWT）到期后
原路径是人工 SOP 重签重配；R6 让 svc bearer **自轮换**——由「当前有效 svc bearer
自身」认证的两个端点（密钥不出 oj，新 token 仍由 `jwt.sign` 同一 secret 签发），
消费方零 admin 介入、零密钥暴露、跨重启可恢复。

- **feat（serve：SvcGate 轮换宽限语义）**：`oj_svc_token` 行过滤从「行存在即有效」
  改为 Rust 侧判定（v0.1.131 教训：`?` 占位符跨方言不可靠）——无 `status`（存量行）
  /`status='active'` 恒有效；`status='superseded'` 仅在 `grace_until`（epoch 秒）
  未过时有效，**过期自动移出有效集**（= 吊销，40311 同路径，无需删行）；
  未知 status fail-closed 拒。`grace_until` 宽容解析 i64/文本列（pg 驱动差异）。
- **feat（serve：admit scopes 豁免 R6 自轮换端点）**：
  `/system/service-token/rotate`·`/current` 加入字面豁免表（同 `/auth/obo` 先例）——
  read 档 bot 也必须能自轮换，强制 write 档反而是提权面；**jti 门照常**
  （吊销/宽限移出的旧 bearer 换不动）。
- **feat（sample：`system/service-token` 模块）**：`POST …/rotate`（旧行置
  superseded + 24h 宽限 → 同 name/scopes 签新 token 落库 → 返回新 bearer）+
  `GET …/current`（取该 name 最新 active bearer，跨重启恢复面）。幂等护栏：
  宽限内的旧 bearer 再 rotate → 409（同一 name 任意时刻至多一行 active）。
  认证 = 守卫验签 + SvcGate jti 门（fail-closed）+ `claims.svc/jti` 取身份。
- **feat（sample：admin 签发端点与迁移 0003）**：`oj_svc_token` 增列
  `status`/`grace_until`/`token`/`expires_at`（三方言）；签发响应带
  `expires_at`，明文 token 落库——**暴露面不变**：admin list 永不选择 token 列，
  明文只出现在 create 响应与 svc 自认证的 `current`（同主体）。存量行无 status
  视为 active（零破坏）。
- 未做（R6 范围声明）：`rotates_at`/`rotation_policy` 服务端主动续签（消费方
  惰性 rotate 已覆盖诉求，yagni）；「永不过期」另立 R 项；obo 受托 token 维持
  到期即废。验收口径：旧 token 宽限过期后 40311（SvcGate fail-closed）。
- **fix（serve：SvcGate miss 穿透，v0.1.132 验证期修正）**：`admits` 缓存未命中
  时穿透重查一次再判——**新签发/轮换的 jti 即时可过门**（否则轮换后新 bearer
  要等满 30s TTL，"无感知续期"验收不成立）；正缓存语义不变（吊销/宽限移出
  仍 ≤30s 生效），查库失败/无行恒拒（fail-closed）。
- **fix（oj：SvcGate 装配跟随 db 重定向）**：`oj test` 走 `db.test` 时 JS 侧
  经 `db_override` 写测试库，SvcGate 却读物理 default——jti 门查无行 fail-closed，
  测试库下 svc 凭据一律 403。装配键改取 `profiles.db`（与迁移/seed 同口径）。
- **fix（sample：current 端点 select 漏 status 列）**：过滤条件读 `r.status`
  却未选择该列，存量行全部被当 active，同秒 created_at 平局时会取到 superseded
  旧行——`select` 补 `status`。

## v0.1.131（2026-11-12，未打标签）

上游能力需求 R7：同运行时**进程内 dispatch 原语**——handler 作为代理/编排层
（典型：bot 代理 obo 换签后转发 `tools/call` 到 `POST /api/mcp`）时，进程内
`fetch` 回环要占第二个公共 actor 槽，并发 ≥ pool_size 全池互相等待永久挂死。
采用 R7-B 方案：`bridge.call` 把目标 endpoint 派发到**隔离的内部 actor 池**，
公共池不再被自环耗尽。纯增量原语，/mcp/obo/admit/tenant 链路语义零变化。

- **feat（bridge：`bridge.call` 进程内 dispatch，v0.1.131）**：JS 侧
  `await bridge.call({ method, path, headers?, body? })` → 标准 WHATWG
  `Response`（`status / headers / json() / text() / arrayBuffer()`）。目标
  endpoint（业务路由、`{base}/mcp`、`{base}/rpc`、`{base}/health`、
  `{base}/plugins`）经既有 handle/mcp_http 管线执行——准入/租户/超时/契约
  语义与外部 HTTP 完全一致，但目标 handler 在**内部分发池**（独立 JsActor
  池，`server.dispatch_pool_size` 配置，缺省 = `pool_size`）上运行，不占公共
  槽。验收：公共池 = 内部分发池 = 1（最苛刻条件），自环代理并发 4 + 连续
  第二批全 200 无挂死；`/api/mcp` tools/call 经 bridge.call 转发并发 3 全
  200 且 isError=false。
  - 注入走槽位后填（`StableState.dispatch` OnceLock，`app_with_exec` 装配期
    set；照搬 `reload_bridge` 惯例）：`oj serve` 与 `oj test` 均经
    `App::from_config` 装配可用（后者走真实管线、有真实副作用）；裸嵌入式
    （不经 App 自建 Bridge）槽空 → 点名报错
    `dispatch not available (not running under an App — oj serve / oj test)`（fail-closed）。
  - 二级嵌套护栏：已在内部分发池上运行的 handler 再 `bridge.call` → 503
    `nested bridge.call is not supported`（放开会让等待环在池内重现）。
  - 响应体整体缓冲（非流式）：上限 64 MiB、缓冲等待 30s，超限/超时收敛 502
    `dispatch response is streamed or exceeds the body cap`——SSE/长下载类
    端点不适合经 bridge.call 转发。
  - 热更每代重建自己的槽与 hook（各代 `from_config` 独立接线），无跨代串号。

## v0.1.130（2026-11-11，tag `v0.1.130`）

MCP/机器人三痛点（spec 2026-11-11）：**模型看不懂接口**（description 透传）、
**机器人凭据越权**（svc token 三档 scopes + 代操作遮蔽）、**机器人难以代表员工
操作**（obo 换签）。oj-auth 插件同步 bump 0.1.0→0.1.1（守卫端 claims 透传）。

- **feat（oj-auth 守卫 + bridge：JWT 自定义 claims 与可控 TTL）**：`jwt.sign` 载荷扩为
  `{ sub, roles?, claims?, ttl_secs? }`——`claims` 对象**平铺**进 JWT 顶层（保留键
  `{sub,roles,iat,exp}` 拒绝，防伪造时效与 flatten 重复键）；`ttl_secs` 指定有效期，
  服务端钳制上限 **90d**（`JWT_TTL_CAP_SECS=7_776_000`）。守卫端旧 token（无自定义
  claims）零破坏，`http.user.claims` 读回全部自定义 claims（flatten 孪生形状）。
  - 配套租户生效变化：`tenant.require_signed_claim: true` 部署下，`claims.tenant`
    的租户门只认**验签后 claim**（裸头不自证）；换签 token 原样复制 `tenant`。
- **feat（contract/openapi/mcp：路由 description 透传）**：`api.ts` 的
  `<verb>.schema.description`（顶层与属性级，**仅 string**——非串 fail-fast）进
  OpenAPI `description` 键与 `/mcp` tools/list 的 `description`；未声明路由回落合成
  summary（叠加既有 `(no declared input contract — inspect source)` 后缀，字节兼容
  对拍 md5 基线全等）。写给模型看的路由说明书：开发者代码声明优先，管理端可补。
- **feat（serve：svc token 三档 scopes + jti 吊销门，三面同规则）**：`claims.scopes`
  为 `["read"|"write"|"destructive"]` 数组——get→read、post/put/patch→write、
  delete/del→destructive；**缺席 = 全量随 roles（旧 token 零破坏）**，present-but-empty
  = 全拒（显式 `null` 同判全拒），未知档 = 档位不符拒。单点收口在 admit（守卫 verify 之后、租户提取之前，
  冻结序 scopes→jti→act_mask），三个调用面**同规则**：`/mcp` tools/list 展示裁剪
  （只裁可见性）、tools/call 与 `/rpc`/直连 REST 逐请求拦（文案逐字
  `missing scope: <tier>`）。
  - jti 门：svc 凭据（`claims.svc` 存在）逐请求查 `oj_svc_token` 表（静态 SQL，
    SchemaRegistry 外白名单同 `_oj_migrations` 先例），30s TTL 缓存——创建与吊销
    双向生效滞后上限 30s；查库失败/无行 **fail-closed**。
  - 无 default db 而鉴权开启 → WARN「svc tokens cannot be verified」且 svc 恒拒
    （不静默放行）。
  - 端点级豁免：`/auth/obo`、`/mcp`、`/rpc` 不做 scopes 端点级判定（POST 在此是
    **传输动词**非业务动词——scopes 按工具/路由在执行面以真实动词收口）；jti 门
    在端点级照常。
- **feat（serve：代操作遮蔽 `server.mcp.act_mask_destructive`）**：缺省 false
  （零行为变化）；true 时 `claims.act` 存在的会话（obo 换签而来）一律拒 delete
  （403 `destructive tools are masked for delegated sessions`）且 tools/list 隐藏
  destructive tool。**推荐开启**的运营选项。
- **feat（sample：`/auth/obo` 换签端点 + admin 运营端点，v0.1.130 sample 迁移三表）**：
  - `POST /v1/api/auth/obo`（svc token + `{provider, external_sub}` → 员工受托
    token，10min，`claims.act.sub` 指回 svc 名）：四失败路径错误码契约
    **40310 未绑定 / 40311 jti 已吊销 / 40312 非 svc 凭据（claims.svc 存在**且
    **roles 含 bot 方过，双查纵深）/ 40313 员工已停用**
    （信封 `code` 是契约，>599 落 HTTP 500）；每次调用（成败均）落 `oj_obo_audit`。
  - admin：`service-token`（签发返回**唯一一次明文**/列表/吊销）、`bot-binding`
    （CRUD+CSV 导入导出）、`obo-audit`（分页+CSV 导出）。迁移新增
    `oj_svc_token` / `oj_bot_binding` / `oj_obo_audit` 三表（admin 模块 0002）。
- **feat（mcp/rpc：isError 与 error 统一 `[code=<n>] <msg>` 前缀，文案冻结）**：
  业务信封错误与非 2xx 信封体的 text/message 一律 `[code=<n>] <msg>` 前缀
  （非信封体原样）——agent 侧可程序化解析错误码（含 obo 40310-40313）。
- **边界（重要）**：`/ws`（WebSocket 升级）**不经 admit**（scopes/jti/act_mask
  三门均不查——升级面沿用守卫 verify；需约束时勿把敏感路由开 WS）；线路 A
  （`oj mcp` 离线 codegen）不受三档 scopes 展示裁剪影响（静态快照，鉴权/执行
  仍由服务端收口）。`tools/list` 结果**勿跨会话缓存**（scopes 裁剪因 token 而异，
  展示面每次请求实时计算）。
- **sample**：`config.yaml` 增 `server.mcp` 示范段（modules 白名单排除 auth/admin +
  `act_mask_destructive: true`）；新增 `src/bot/wecom/api.ts` 企微回调骨架
  （MsgId 去重 → obo → tools/call → 中文模板回复）；`user/account` GET 补声明
  description。
- **文档**：devkit 四件套逐条对齐（api-manual §8 jwt.sign/§14 MCP/错误限制表、
  scenarios 场景 75 企微端到端、SKILL 陷阱速查、README 交叉引用）；新增
  `docs/devkit/mcp-bot-guide.md` **MCP 机器人对接指导手册**（「从零到上线」任务
  导向：线路选型 / 运营开通清单 / 凭据模型 / obo 四码分流 / `[code=<n>]` 解析 /
  运维手册 / 上线检查单，随包分发）。
- **测试**：e2e 拆 `e2e_svc.rs` 独立二进制（插件每进程单例——auth 配置不同的 boot
  不得同进程混跑）；四用例钉 description 透传/scopes 三面矩阵/obo 全失败码+审计/
  tenant 复制，既有 e2e 60 用例零回归。
- **验收待办（人工）**：P1 加 description 前后的模型任务成功率对比（5-10 条自然
  语言任务对 sample MCP 面人工跑）未执行——机械锚（description 键逐字透传）已由
  e2e 钉住，人工对比结果待补录本节。
- **fix（sample，CI typecheck 红转绿）**：`bot/wecom` 骨架 `r.json()` 返回 `Json`
  联合类型未收窄（6 处 TS2339）→ 两个调用点各补一次形状断言；`cert/renew` 的
  `#_shared/guard` 在 tsc paths 扁平候选下被 `admin/_shared/guard` 遮蔽（TS2305，
  运行时按就近模块根解析无此问题）→ 改相对导入 `../_shared/guard` 消歧。

## v0.1.129（2026-11-09）

- **feat（bridge，SQL 构造器：语句级跨租户身份 `db.table().forTenant(id)`，需求
  #8.5）**：此前跨租户只有两极——`db.asSystem()`（请求级**全关**）与 `db.asTenant(id)`
  （请求级、仅匿名、三道门禁）。新增语句级第三极：链上 `forTenant(id)` 让**单条**构造器
  语句以服务端派生的租户 id 执行，**只换注入值、不关闭防护**（where 注入 / insert 强制写 /
  update sets 校验 / join ON / fromSelect 常量列全部照常），同请求其他语句仍注入当前请求租户
  （字段随 QueryReq 逐语句传递，不碰 ReqState，toSQL 与 run 天然一致；tx 会话路由同样生效）。
  - 无配置门（与 asSystem 同信任模型：仍强制结构化注入，比全关更严）；命中记审计事件
    `DB_TENANT_OVERRIDE`（U-9 归一口径，detail 带 `from=<请求租户> to=<覆盖值> cross=<bool>
    verb=<动词>`，顶层每语句一次），运维按 `cross=true` 过滤真跨租户。
  - 嵌套防呆：forTenant 只许在**顶层**语句——union 臂 / where 子查询 / exists / cte /
    fromSelect 源 / case-when 任一内层 req 自带 tenant_id 即报错
    `tenant guard: forTenant is only valid on the top-level statement`（独立递归检查，与
    sql_guard 档位无关）；空 / 空白 id 拒绝（`tenant guard: forTenant id must not be
    empty`，Rust 侧为权威，fromJSON 直喂同检）。
  - `asSystem` 请求内 forTenant 为 no-op（全关语义不变、不报错，warn 提示防「期望恢复
    限定」的过曝误用）；toJSON/fromJSON 快照原样携带覆盖（语句语义延续）。
  - 限制：forTenant 语句的 `toSQL()` 产物不可经 `db.query` 回放（裸 SQL 守卫
    `check_tenant_raw` 要求参数含**当前请求租户**，fail-closed 会拒）——直接 `.run()`；
    `db_access` 的 `allow.tenants` 维授权的是**请求身份**，不约束 forTenant 语句实读的行
    （与 asSystem 先例同构）。
  - 红线：id 必须服务端派生（企微 `corp_id` 回调、管理员重设等），**绝不可取请求参数**；
    模板后端两处「保留裸 SQL」注释论证（A1/A2）可据此收敛为构造器。

- **fix（serve，静态压缩 single-flight 收尾竞态）**：并发同键请求在 macOS CI 偶发
  `concurrent_misses_compress_once` 红。follower 循环内「查缓存」与「读 INFLIGHT 登记」
  之间有 await，leader 在间隙完成 rename 落盘 + guard drop 清键后，follower 见键已移除
  直接答 `None`——把已落盘的压缩字节错答成 miss（并发请求响应体不一致）。改为键移除后
  先复查一次缓存再答 `None`（guard drop 在 rename 之后，键移除 ⇒ 文件必已落盘；无收益
  路径复查仍得 `None`，语义不变）。`concurrent_misses_compress_once` ×50 本地全过。

## v0.1.128（2026-11-09）

**feat（bridge，SQL 构造器：`fromSelect().orIgnore()` 三方言闭环）**：此前
sqlite 构造期拒绝（v0.1.82）、mysql 组合渲染 `ON DUPLICATE KEY UPDATE pk=pk`（源 SELECT
含同名列时 1052 歧义）、pg 的 `lit` 列一律 `CAST($n AS TEXT)`（写入 BIGINT 列类型错）三处
缺口全部闭环，同一段构造器代码三方言构造并执行成功：

- 新统一分派点 `ignore_strategy(dialect, from_select)`：VALUES 形态 sqlite/pg 渲染
  `ON CONFLICT DO NOTHING`、mysql 恒等赋值（**既有行为零回归**）；fromSelect 形态
  sqlite 渲染 `INSERT OR IGNORE`（冲突解决子句可跟 SELECT——upsert 子句只能跟 VALUES）、
  mysql 渲染 `INSERT IGNORE`（`VALUES()` 形态已弃用、恒等赋值 1052 歧义，均不采；
  **不再要求主键**）、pg 渲染 `ON CONFLICT DO NOTHING`。
- 前缀补丁锚 `INSERT INTO ` 构造期校验、不匹配返回 Err（release 生效，绝不静默退回
  普通 INSERT）；这是唯一 sanctioned 的生成串改写点。
- pg 的 `lit` 列在 INSERT 直接源渲染裸参数，类型由 INSERT 目标列推断（嵌套子查询/
  union/CTE 内保持 CAST——推断只覆盖直接源顶层列清单）。
- **只幂等唯一键冲突**：无唯一约束时三方言冲突子句都是空操作，连跑两次产生重复行
  （真机验证）——目标表须真有唯一约束。
- **语义宽度有意保留差异**（统一性落在分派点）：sqlite/mysql 的 fromSelect 宽形态
  （`OR IGNORE` / `INSERT IGNORE`）把 NOT NULL/CHECK/截断违例静默跳过/降级为告警，
  pg 的 `ON CONFLICT DO NOTHING` 只跳过唯一键冲突——**故障模式跨方言相反**。
  mysql 内部 VALUES（窄）/ fromSelect（宽）两形态宽度不同，同为有意保留。
- 文档误标更正：devkit 四件 + `docs/api/06-db.md` 中「sqlite 不支持 orIgnore+fromSelect」
  「绕行走裸 `db.exec`（三方言通用）」等旧条目全部改写（后者实为 sqlite 专属，MySQL 1064 /
  PG 语法错）。
- **下游联动**：oj-module 模板迁移（`notify.ts` 两处 `db.exec` 裸 SQL）须在本版 tag
  之后，并抬 MIN_OJ_VERSION ≥ 本版（v0.1.126 消费侧联动惯例）。
- 真机验证（本机容器，CI 无 OJ_TEST_* 恒 skip）：sqlite / PG 16.15 / MySQL 8.4.11
  三方言「跑 3 次仍 2 行 + 首跑 affected==2」幂等腿 + 租户守卫腿全 PASS
  （`from_select_or_ignore_idempotent_all_dialects`）。

## v0.1.127（2026-11-09）

**feat（serve，启动分相位耗时日志）**：冷启动逐相位打印累计耗时（`stderr`，
不受 `RUST_LOG` 影响）：`oj: startup: migrate gate (auto|verify) …`、`seed replay …`、
`fixtures …`、`ext_boot prewarm …`、`route tables …`，listening 行追加
`startup …` 总耗时（自进程装配起算）。观测不改行为——排"重启越来越慢"先看这组数。

**fix（oj exec 噪音）**：`oj exec` 不再打印 `[oj-serve] host ABI_VERSION` 与逐插件
`[oj-serve] plugin …` 启动横幅、以及 `warn: audit is enabled but audit.allow is
unrestricted…` 启动告警（`assemble_backend` / `assemble_plugins` 新增 `quiet` 参数，
exec 传 `true`；`oj serve` / `oj test` / `oj migrate` 输出不变）。

**feat（serve，`{base}/_system/health` 诊断增强）**：health 响应新增
`cfg_sha256` / `loaded_at` / `config_age_secs`（热更代际指纹与本代时长）、
`uptime_secs` / `pid` / `cpus`（进程与运行时）、`modules`（本代挂载模块清单）。
字段均为低敏（无凭据、无 config 值），端点保持匿名可访问的监控语义不变；
首次启动 `cfg_sha256` 为空，首次热更提交后填入。配套改动：`/_system/config` 的
`loaded_at` 由 JSON 字符串（epoch 秒的文本形态）改为数值（epoch 秒），与 health
对齐——消费方若按字符串解析该字段需适配。

## v0.1.126（2026-11-08）

**fix（bridge / exec，`"oj"` token 打包形态重定向，OJ-10）**：linux glibc 发行包的 `bin/oj`
启动器以「ld-linux 作程序」拉起 `oj.bin`（绕开宿主 glibc 版本限制），serve 进程映像是随包
加载器，`current_exe()` 指向 `ld-linux` 而非可执行体。`exec.run(["oj","migrate",…])` 因此
spawn 出 `[ld-linux, "migrate", …]`——ld 把 `"migrate"` 当共享对象加载，exit 127（
`error while loading shared libraries: migrate: cannot open shared object file`），
`@oj-bin/oj` glibc 包默认启动方式下 `ojm install` 等 `_lifecycle` 迁移全线不可用。
修复：`"oj"` 解析对齐 `daemon_reexec_cmd`（oj/src/serve_cmd.rs）的既有判定、候选序与
理由——双闸门（启动器导出的 `OJ_BUNDLED_LD` 在 **且** 进程映像确为 `ld-linux*` /
`ld-*.so*`；双闸门排除测试进程内并发 `set_var` 的误触发）命中时自动解析为
`随包 ld-linux --library-path <bin>/lib <bin>/oj.bin`，子链零宿主组件、用户 argv 原样接在
前缀之后；`oj.bin` 缺失回退 `<bin>/oj` 启动器脚本（kernel shebang），两者皆缺 →
fail-fast 点名（不静默回落 `current_exe()`，杜绝重放 127）。非打包形态（macOS / Windows /
musl）行为逐字节不变；`exec.allow` 裸名首 token 与 fail-closed 语义不变；此前部署侧
`ojmig` 类消费方 wrapper 补丁可撤。`CommandResolver` 返回类型 `PathBuf` →
`ResolvedCommand { prog, fixed }`（DIP 契约内演化；`fixed` 固定前置参数仅打包形态非空），
`PreparedExec` 与两个 spawn 点（`op_exec_run` / `op_exec_spawn`）同步消费。

- 测试：`loader_image_detection`（加载器映像判定）、`oj_token_packaged_layout`（双闸门 /
  打包前缀 / 脚本回退 / Err 点名 / env 缺省直通，tempfile 布局夹具、零 env 变异）。
- 消费侧联动（oj-module，单独交付）：`ojm vendor` 的 `MIN_OJ_VERSION` 抬高到 ≥ 0.1.126。

## v0.1.125（2026-11-07）

**feat（oj CLI，`oj migrate --with-seed`）**：为 `oj migrate` 增加 opt-in 旗标
`--with-seed`（与 `--baseline` 互斥）。迁移成功后，对同一批模块（`s.modules`，
含 `--module` 过滤）在同一命令、同一目标库连接上**紧接着重放各自的 `seed.sql` /
`seed.<dialect>.sql`**，执行顺序严格 migrate→seed。补齐 U7 缺口：此前 `ojm install`
安装带 seed 的模块要等下次冷启动（app.rs `!reused` 门禁）才灌数据。seed 走幂等
INSERT（`INSERT OR IGNORE` / `INSERT IGNORE` / `ON CONFLICT DO NOTHING` 等），
可重复执行；作用域严格按模块根 `pick`，不整树扩散、不跨模块串台；无 seed 文件即
no-op，不传旗标行为逐字节不变。

- **fix（checks，`lead_word` 注释绕过根因修复）**：`lead_word` 改取
  `code_tokens(stmt)[0]`，`/*x*/ DROP TABLE t` 这类行首块注释不再让语句头误判为
  注释内容；`code_tokens` 提为 `pub(crate)` 供运行期门禁复用。
- **security（`--with-seed` fail-closed 运行期门禁）**：新入口 `seed_stmt_allowed`
  采用白名单——只放行幂等 INSERT，拒绝 DDL / UPDATE / DELETE / REPLACE /
  PRAGMA / ATTACH / 事务控制 / `INSERT … SELECT`；执行前对全部 seed 文本**完整预扫**，
  任一语句不合规即整轮拒绝、零副作用。方言以目标库为准（冷启动既有 S006 仍按文件
  方言，互不干扰）。这是 opt-in 新入口的纵深防御，不是针对已签名恶意包的完整沙箱。
- **contract（JSON 输出与退出码）**：`--format json` 在保留 `results` 的前提下新增
  顶层可选 `seed` 对象（逐模块 `ok` / `file` / `dialect` / `stmts` / `error`），不污染
  迁移 `results`；顶层 `error` 仍只表迁移装配失败。seed 失败使整条命令**退非 0**，
  并在 stderr 前置人类可读诊断（下游 `code !== 0` 先于 JSON 解析返回，stdout 的
  `seed` 字段主要面向运维/CI 直跑）。
- **test（对抗性探测钉死）**：补 args/flag 冲突、checks 注释绕过与白名单、
  seed 全预扫零副作用 / 幂等 / 逐模块作用域 / `--module` 过滤 / 迁移失败跳过 seed /
  seed 执行失败退非 0 等用例（`cargo test --release -p oj --lib` 311 passed）。
- **docs**：devkit 四件（api-manual / scenarios / SKILL / README）、`db-guide.md`、
  `docs/modules/04-oj-cli.md` 与本版用户可见变更对齐。

**交付边界**：本轮只交付 oj-bin 侧 CLI 能力并验证；下游 `oj-module`（安装器）为只读，
`buildMigrateCmd` 尚未传 `--with-seed`、`platform.exec` 白名单与 `MIN_OJ_VERSION` 未联动，
U7「装完即数据面就绪」的安装端到端闭环留待下游单独交付（设计见
`docs/superpowers/specs/2026-11-07-oj-seed-on-install-design.md`）。

## v0.1.124（2026-11-05）

- **fix（serve，reload force 值口径收紧）**：裸 `?force`（query 中只有键、无 `=` 的旗）
  此前被视同强制——与对外文档「值取 `1`/`true`」的契约相悖且未记载（v0.1.123 终审
  M1）。收紧为**未强制**（fail-closed：未记载的输入绝不触发特权强制换代）。文档契约
  本就如此声明，调用方无需变更；自动化工具请始终发 `force=1`/`force=true`。
- **test（serve，force+busy 串行钉死）**：持锁下 `trigger(true)`/`trigger_sync(true)`
  仍 409——force 仅在 `try_lock` 之后消费，串行化优先于强制旁路；`query_flag` 用例补
  裸旗断言（终审 M3）。

## v0.1.123（2026-11-05）

**feat（serve/oj，reload force 旁路）**：`POST {base}/_system/config?force=1`（取值
`1`/`true`，值不区分大小写）与特权 JS `server.reloadConfig(force)` 支持**强制热更**
——`force=true` 跳过 unchanged 幂等闸门，零差异也照常影子装配换代（`unchanged` 恒
false、`applied` 可为空）。busy 串行锁（并发 409）与空 body 校验（400）**不豁免**；
force 不改变闸门基线（强制换代后无 force 调用仍按幂等判定）。不传 force 行为逐字节
不变。设计动机：为 ojm 安装器去 `ojm_install_seq` 哨兵铺路——「同版本重装收
unchanged」从此是幂等成功语义（活代已与盘上一致），安装器侧采纳另行交付
（设计：`docs/superpowers/specs/2026-11-05-ojm-reload-force-design.md`）。

- **fix（oj/tasks，cron fail-fast）**：cron driver 线程拉起失败由 eprintln 吞掉改为
  返回 `Err` 经装配层 `?` 上抛中止装配——绝不静默「服务照常跑但 cron 永不触发」
  （v0.1.122 终审 deferred minor ①）。
- **test（bridge，B12 并发换代回归）**：写侧连续 2000 代换代、读侧并发取快照——
  锁定快照代际原子（registry/modules/旗标同代，torn 快照即红，经两步写突变验证
  用例牙齿）+ 旧代 pinned 快照换代后原样可读（终审 deferred minor ②）。

## v0.1.122

**feat（serve/oj，热装配）**：`_system/config/reload` 覆盖 manifests 锁——release 部署
（`oj build` 产 `dist/` + 版本锁）运行中**装/卸/升级模块免重启**。源需求：oj-module
`docs/plans/20261105-upstream-oj-pr.md`（方案市场安装闭环的上游宿主侧）。

- **锁纳入 reload 检测**：`POST {base}/_system/config`（或特权 JS `server.reloadConfig()`）
  除 config sha 外**同时 diff `dist/manifests.yaml` 锁**；锁变 → 影子装配（与冷启动
  **同一装配函数**，重建 registry/modules 白名单）→ 单指针换代。幂等判定升级为
  「sha **与** 锁**双双未变**才 `unchanged`」。
- **`applied` 模块条目契约**：`+<name>@<ver>`（安装/升级新版本上线）、`-<name>@<ver>`
  （卸载），按名排序；**升级 = `-旧@v` + `+新@v` 成对**。只改锁不改 config 也会触发。
- **空锁 = 卸载全部**：reload 路径放行空锁（合法空装配，模块路由全 404、health 存活）；
  **冷启动空锁仍 fail-fast**（忘跑 `oj build` 报错不变）。
- **抢注拦截（B16）**：复用路径新代**新增**的模块名命中 `platform.modules` 特权名单 →
  reload 400 点名 `must not be hot-installed`（热装特权名 = 继承特权，必须阻断）；
  特权模块只能由部署方放入 `platform.root` 后重启。旧代已有的特权名豁免（不误伤受控根
  产物）。失败零副作用：影子装配失败零指针移动，旧代继续服务、代际不动。
- **换代原子性（D3）**：registry/modules/guards 每请求钉住单一 `PerGenAssembly` 快照
  （8 个读点全部经代际槽）——卸载模块的在途请求按旧代语义 drain，无混代、无 `bound_db`
  改道（B12）。
- **可观测**：`GET {base}/_system/config` 新增 **`modules`** 键（当前代挂载模块清单
  `name@ver` 排序）；`ojInfo()` / `oj info` 的 `build` 段新增 **`capabilities`**：
  `reload.assemble_modules` / `reload.anon_per_reload` / `reload.cron_survives`。

**行为修正（如实登记，可能由绿变红）**：
- **冻结段三清单纠正**：`vars` / `oidc` / `db_query` / `db_trace` / `ws` 段改动旧版被
  默认臂**静默误标进 `applied`**（实际从未热生效——装配期冻结红线），现如实归入
  `restart_pending`，须重启生效。依赖「改 vars 后 reload 即生效」假象的部署需改流程。
- **`auth.anonymous_paths` 命中即前置管线短路**（B19 配套）：命中条目的请求**不再调用
  守卫 `verify`**（回环/无 auth 形态本就不调）；自研 auth 守卫若依赖「匿名请求也有
  verify 调用」的计数会看到下降。`tenant.anonymous_paths` 不变——它仍不免验签（只豁免
  缺租户头 400）。
- **保留段黑名单**：`auth.anonymous_paths` 条目落在 `_platform` / `_system` /
  `_lifecycle` / `tasks` 前缀下 → 装配期 fail-fast（报错点名）；`auth` 段不在黑名单
  （`/auth/login` 是业务匿名路由）。

**fix（tasks，cron driver 宿主迁移 + 换代 resume 闸；如实登记）**：
- **宿主 bug**：cron driver 原挂在**调用方 runtime** 的 `tokio::spawn` 上——reload 经
  `spawn_blocking` 线程装配换代时，该 runtime 随线程消亡，driver 被 kill（reload 后
  cron 永不再触发的隐性炸点）。现迁**独立 std 线程 + 自持 current_thread runtime**
  （`cron-driver`），随进程存活。
- **双发窗口关闭（US-3）**：换代交接旧池 flag 置位 → 新池**闭门装配**（cron driver /
  Worker / TLA 任务全部 hold 在 `resume` 闸门口）→ 旧池 `shutdown_and_join`（10s 有界，
  超时 500 拒绝本次 reload 且回滚完整）→ 统一放闸。消灭「新旧两池同时在跑」的双发窗口；
  reload 后 cron 仍触发且**恰一次**（B11，e2e 分钟对齐腿钉住）。

**e2e**：热装配 BDD 四腿——`hot_apply_install_uninstall_cycle`（装→applied⊇`+b@1.0.0`→
GET 200→卸→`-b@1.0.0`→GET 404）、`hot_apply_squatting_rejected`（受控根摘除后热装特权名
400 点名、特权不继承、代际不动）、`hot_apply_uninstall_last_module`（空锁卸载全部、health
存活）、`cron_survives_reload_fires_once`（`* * * * *` 跨换代恰一次）；单测腿见各任务
（锁 diff/空锁门/抢注/闸）。

**文档**：api-manual「配置热更新」（热装配小节 + applied 契约 + GET `modules` +
ojInfo `capabilities`）、「匿名路径」（保留段黑名单 + 命中即短路）、`server.reloadConfig`
错误表（抢注 400）、ojInfo 示例；scenarios 场景 71（热装/卸照抄）；SKILL 陷阱速查六行；
devkit README v0.1.122 落地段。

## v0.1.121

**feat（seed，按方言选文件）**：模块 seed 此前只认 `seed.sql` 一个文件名，一旦内容带
MySQL 专有写法（如裸写保留字列 `key` + `INSERT IGNORE`），同一份文件在 sqlite/pg 上必炸；
反之写成 sqlite 惯用法下发 MySQL 也会 1064（源需求：oj-module 根级方言副本与模块内通用件
长期漂移，`docs/migration/oj-requirement-seed-dialect.md`）。现与迁移文件的方言覆盖语义对齐。

- **选择语义**：`seed.<tag>.sql`（tag = `sqlite` / `mysql` / `pg`，同 `migrate::dialect_tag`）
  存在即**胜出**，`seed.sql` 只做兜底，**绝不双跑**。扫描按文件名**精确匹配**，不依赖
  `is_file` 的大小写不敏感行为（macOS/Windows 上 `SEED.MYSQL.SQL` 会被命中并执行，Linux 不会）。
- **不再静默**：模块只有别的方言的 seed 且无通用件 → 启动 warn 点名（聚合一条，列出全部文件）；
  标签拼错（`seed.postgres.sql` / `Seed.Sql` / `seed..sql`）→ warn 提示规范名并忽略，
  `oj check` 报 S006。成功日志补 `file=` 与 `dialect=`，一眼可核对实际跑的是哪份。
- **静态检查跟进**：S003 的跨模块 SQL 扫描与 S006 幂等门禁覆盖全部变体；幂等判据改为
  **按文件所属方言**取白名单（sqlite：`OR IGNORE` / `OR REPLACE` / `ON CONFLICT`；
  mysql：`OR IGNORE` / `INSERT IGNORE` / `ON DUPLICATE KEY`；pg：`OR IGNORE` / `ON CONFLICT`），
  通用件仍走三方言并集。`migrate_cmd` 与 `load_fixtures` 复用同一函数时传 `None` 保持原判据。
- **顺带收紧（可能由绿变红）**：幂等判定先剥 `--` / `/* */` 注释与 `'…'` / `"…"` 字面量，
  再按 token 相邻匹配——只在注释或字符串里提到 `ON CONFLICT` 的语句不再算幂等。
- **门控前置**：「无 default 库」的 warn 现在只在工程**确实有 seed**（含方言件与错名件）时打，
  零 seed 的静态站/纯 KV 工程不再每次启动刷一条无关告警。
- **回归用例**：seed 单测 8 条（方言件胜出 / 无通用件也能跑 / 不匹配告警 / 多文件聚合告警 /
  错名标签含大写 / 零候选 `any_seed` / 畸形文件名不 panic / 候选枚举），checks 单测 3 条
  （S006 逐变体点名真实文件 / 三分方言正反例含注释与字符串反例 / 错名文件报错），
  build 用例补 `seed.mysql.sql` 进 dist 的字节一致断言。
- **文档**：api-manual「seed.sql / seed.<方言>.sql」小节、三层 SQL 文件表、S001–S008 段、
  部署清单、热更表、限制表；db-guide 种子行；oj-test-guide 生命周期与 fixtures/seed 纪律表；
  SKILL 陷阱速查；devkit README v0.1.121 落地段。

## v0.1.120

**fix（db，mysql 两步取 id 跨连接）**：`insert(...).returning(["id"])` 在 mysql 上取回的
自增 id 可能是**别的连接**上一次插入的值（源需求：oj-module `docs/prd/framework-verification-playbook.md`
§11 U2——真库演练建号返回 59、库内真值 5；广播返回 `b:58`、真值 `b:1`）。

- **根因**：mysql 无 `RETURNING`，构造器先 `INSERT`、再 `SELECT LAST_INSERT_ID()` 两步。
  `LAST_INSERT_ID()` 是 **session 级状态**，而 `Exec::Pool` 臂的两次执行各自向连接池
  acquire/release（`SqlxAccessor::query/exec` 直接用 `&self.pool`），两条语句**不保证同一连接**
  ——无并发也可能读到该连接上别人的插入。
- **修复**：`Exec` 新增 `Owned(Box<dyn TxSession>)` 臂；路由为 `ExecRoute::LastId` 且目标是池时，
  先 `begin()` 开一次短事务，insert、`SELECT LAST_INSERT_ID()`、commit 全在同一连接上，
  成功后 commit、失败 rollback。事务内（`Exec::Tx`）路径不变——本来就在同一会话。
  因 `begin()` 是 `DataAccessor` 的共同抽象，核心 `SqlxAccessor` 与 FFI 插件
  （`oj-db-mysql`）**一处修两边**；pg/sqlite 走单语句 `RETURNING`，零影响。
- **顺带收紧原子性**：取 id 失败或 commit 失败同样回滚并报错，不再留下「写入成功但调用方
  只拿到错误」的半成品。语句超时沿用池路径口径（超时丢弃 future 后由 `LastId` 分支回滚）。
- **回归用例**：`query_tests.rs` 新增 `PinProbe` 夹具（`TxSession` 记录走没走钉住的会话、
  `query_with_params` 故意返回 999 模拟另一条连接），三条用例覆盖「钉同连接」「取 id 失败回滚」
  「insert 失败回滚且不再查 `LAST_INSERT_ID`」；移除修复时必红（实测 `data:[{"id":999}]`）。
- **文档（无 JS API / 报错文案变更）**：db-guide §6「insert 取回主键」与 §7 去掉「并发请放
  `db.tx`」的旧劝告，改为「宿主已钉同连接、事务外也安全」；api-manual §6 能力位注、scenarios
  场景 45 ①、SKILL 陷阱速查同口径；`bootstrap.js` 的 `returning(cols)` 注释同步。

## v0.1.119（未打标签）

**feat（serve，静态压缩缓存分层）**：`compress-cache` 目录文件过多时的效率优化——
缓存文件按键哈希前缀分层落盘（源需求：缓存目录条目数随站点文件数线性膨胀，
单目录过大拖慢查找与逐出扫描）。

- **分层布局**：缓存文件由 `<cache_dir>/<key>` 平铺改为
  `<cache_dir>/<key 前 2 hex>/<key>`（256 个子目录；键首段即 sha1 hex）。落盘
  （tmp+rename）、命中直读、代际逐出扫描都只触碰本键所在的子目录，单目录条目数
  恒定在「单文件旧代数」量级，不再随站点文件数增长。
- **旧缓存自动迁移**：启动装配静态层时执行一次性迁移（`migrate_flat_cache`）——
  顶层的旧版平铺键文件 rename 进对应 `<2hex>/` 子目录（内容不变，命中继续有效），
  遗留 `.tmp-` 残件删除；已分层的目录顶层只剩子目录，迁移空跑。迁移是缓存派生
  数据操作，任何一步失败静默放过（fail-open：下次 miss 现压重写）。
- 无配置项、无 JS API、无报错文案变更；`compress_cache_dir` 三态语义不变。

## v0.1.118

**feat（serve，入站传输）**：h2c——明文 HTTP/2 prior knowledge 支持。

- `serve` 的 axum 启用 `http2` feature：`axum::serve`（hyper-util auto builder）按连接
  前导自动识别协议，明文直连的 HTTP/2（h2c prior knowledge）请求与 HTTP/1.1 共存于
  同一端口，**零配置**。优雅停机（`serve_graceful`）与热重载（`serve_swappable`）走
  同一 `axum::serve` 入口，自动同享。e2e：`h2c_prior_knowledge_roundtrip`。
- `oj` CLI 的 reqwest 启用 `http2`：CLI 出站对支持 h2 的 https 端点经 TLS-ALPN 自动
  协商（此前恒 1.1）。
- **边界（重要）**：进程内仍无 TLS 终结——浏览器场景的 h2 继续由反代（nginx/caddy）
  ALPN 承担，本变更只覆盖「客户端直连源站」的明文 h2c；WS 仍走 HTTP/1.1 Upgrade
  （RFC 8441 h2 extended CONNECT 未实现），WS 客户端须以 HTTP/1.1 发起，在 h2 连接
  上发 WS 请求按协议语义失败。
- **docs（devkit 四件）**：api-manual 第 4 章 ws.ts 注 + §13 限制表「入站传输协议」行
  （h2c prior knowledge 与 1.1 共存、无 `Upgrade: h2c`、WS 须 1.1、进程内无 TLS）；
  scenarios 场景 70（`curl --http2-prior-knowledge` / `node:http2` 验证与客户端要点）；
  SKILL 陷阱速查补同款；README 汇总行同步。无 JS API / 报错文案变更。

## v0.1.117

**fix（exec，Windows 阻断）**：`exec.run` 命令解析与编码修复（源需求：下游 oj-module
`docs/prd/20261104-oj-windows-exec-resolver-requirement.md`）。

- **R1 Windows `PATHEXT` 解析**：`default_resolve_command` 的 win32 分支按 `PATHEXT`
  补全扩展名（`tar` → `tar.exe`、`cmd` → `cmd.exe`），同目录先精确名再逐扩展名；`PATHEXT`
  缺失回落系统默认列表；仍只搜 PATH 目录（空条目跳过，不搜 CWD）。修复 Windows 上
  `exec.run(["tar", ...])` / `["cmd", "/c", ...]` 恒报
  `exec: command resolve failed`，恢复 `ojm market install` 解包链路。非 Windows 行为零回归。
- **R3② 非 UTF-8 输出有损解码**：缓冲形态（无回调 `exec.run`）不再抛
  `exec: stdout is not valid UTF-8`，与回调形态一致改为有损解码（U+FFFD），结果新增
  `encoding: "lossy"` 标记（仅非法序列出现时携带）；`exec.spawn` 仍返回原始字节。
  修复 Windows 本地代码页（GBK）/ `tar -tvzf` 本地化输出导致的安装失败。
- **docs（devkit 四件）**：`api-manual.md` §6 命令解析与「形态 × 非 UTF-8」表、`SKILL.md`
  陷阱速查（PATHEXT / `chcp` 仅影响控制台不影响管道 / `encoding:"lossy"`）、`scenarios.md`
  场景 39 输出形态与场景 34 排障、`README.md` 同步。

详见 `docs/plans/2026-11-04-windows-exec-resolver-implementation-plan.md`（oj-bin 实施）与
`docs/plans/2026-11-04-windows-exec-resolver-handoff.md`（oj-module 交接）。

## v0.1.116

**feat（serve，OJ-9/10/11 前端性能专项）**：静态层压缩 + 默认缓存策略 + API HEAD 镜像。
**本版含三处默认行为变更**（存量部署升级后响应头面即变，详见下）。

- **OJ-9 静态层按需压缩（默认开）**：web 挂载 GET/HEAD 按 `Accept-Encoding` 协商输出
  br>gzip（`Vary: Accept-Encoding` 恒随可压资源，identity 变体亦带——防中间缓存变体互串）。
  压缩产物**落盘缓存**（缺省 `<config_dir>/compress-cache`，派生数据可整删；缓存键含
  mtime+len+inode+算法+质量，任一变化自然换代；写新清旧恒一代），single-flight + 信号量
  钳并发防冷缓存 CPU 风暴；压缩后 ≥ 原文回 identity；ETag 弱化 `W/` + `If-None-Match`
  弱比较（304 跨编码正确）；HTML（meta 注入/动态 handler）恒内存直压不落缓存。
  关闭：`server.static.compression: false`。
- **OJ-10 两档制默认缓存策略（默认开）**：文件名哈希段（`[-._]` 分隔末段 ≥8 且含数字与
  字母）→ `immutable` 一年；**其余一律 `no-cache` 恒校验**（未哈希资产不误钉；要长缓存
  用 `mounts[].headers` 显式配）。304 与 200 同策略（带 Cache-Control/Vary）。
  关闭：`server.static.web_cache_policy: none`。
- **OJ-11 API HEAD 自动镜像 GET**：仅声明 `get()` 的端点 HEAD 不再 405——以 GET 语义
  贯穿运行（guard/`http.method` 均见 `"GET"`），同状态码/同头/**空体**，`Content-Length`
  保留 GET 原值（流式与 204/1xx 不带 CL）；显式 `head()` 恒优先；非安全方法仍 405
  （现补 `Allow` 头，RFC 9110 §15.5.5）；证书过期门扩及 HEAD。**HEAD 不再是无副作用
  空操作**——探针真实执行 handler，重查询/副作用随探针触发，探针请选轻路由。
- **配置**：新增 `server.static:` 子段七键（`compression`/`compress_min_length`/
  `compress_types`/`brotli_quality`/`gzip_level`/`compress_cache_dir`/`web_cache_policy`）；
  越界/非法值装配期 fail-fast；启动时打一行 INFO（默认生效项 + 关闭键名）。
- **硬排除地板集**（列出也不压）：png/jpeg/gif/webp/avif/ico/pdf/woff2。

## v0.1.115

**feat（db，REQ-12 批量导入三件套）**：`db.import` / `db.importStatus` / `db.importCancel`。

- **G1 三件套**：`db.import(args)` 发起即返 `{taskId}`（前缀 `imp_`，与 `exp_`/`exec_`
  天然隔离）；`importStatus` = `{taskId, state: running|done|failed|cancelled, alias, table,
  rows, errors, bytes, startedAtMs, finishedAtMs, error, samples}`；`importCancel` 幂等。
  任务模型镜像 ExportRegistry——bearer 归属（他人 id 一律 not found）、惰性清扫、审计
  全量。源二选一：`blobKey`（csv/jsonl，经 blob `read_range` 1MiB 窗口流式读，不整读
  内存）或内联 `rows`（≤ `db_import.max_rows`，登记前拒）。
- **G2 方言路径**：全部走多值 INSERT 全参数化（值只走绑定参数，注入红线不破）。append
  直插；upsert = PG `ON CONFLICT (keys) DO UPDATE` 直挂多值 INSERT（spec 临时表路径
  裁决：少类型映射与往返、语义等价；COPY 登记为未来工作）/ MySQL `ON DUPLICATE KEY
  UPDATE`（要求表上有唯一键，缺 → 参数错误）/ sqlite `INSERT OR REPLACE` 仅
  `conflictKeys=["rowid"]`（rowid 是 sqlite 内建准列，白名单放行）；replace = 显式
  `DELETE` + 多值 INSERT（批外单事务；不用 `REPLACE INTO`——FK cascade 语义不同）。
  批收敛 65535 绑定上限 / 列数；**sqlite append/upsert 全单事务**（spec §4.3 性能关键：
  cancel/fail 整回滚 rows=0、库空——与网络方言「已提交批保留」语义不同，文档已明写）。
- **G3 samples 绝对行号**：`samples[] = {line, reason, raw?}`（≤20 条）；`line` = 源文件
  绝对行号（csv 含 header 偏移，1-based）。skip 模式 = 批内逐行 INSERT：单行错记
  sample、行不落库、继续；`errors > maxErrors`（默认 10）→ 整任务 Failed。abort（默认）
  批内错 → 整批回滚 Failed，网络方言已提交前序批保留（rows = 已提交）。
- **G4 幂等口径**：append 重复导入 = 约束错照常上报（不误称幂等）；幂等只由
  upsert/replace 承担。
- **守卫矩阵（放行绝不宽于等效裸 INSERT）**：sql_guard 下目标表已登记且 tenant-scoped
  → fail-closed——Warn 档 `OJ_DB_UNSUPPORTED(capability="import_under_guard")`、Deny 档
  报 `import_under_guard`（守卫只能验「某参数=当前 tid」，无法证明导入每行都属于该
  租户）；Deny + 未登记 → 拒绝（同裸 SQL「cannot verify tenant scope」）；其余逐档
  复用 `check_tenant_raw` 既有裁决。import 侧逐行租户强制（把 tenant 列强制写成当前
  tid）登记为未来工作。op 层复用 db_access write 判定 + `allow_ddl`（replace 需 DDL
  许可）+ 危险写确认 token（replace = truncate 同档），不开旁路。标识符只走
  `quote_ident` + SchemaRegistry 白名单；csv 表头只用于列序匹配，与登记列名不符 →
  参数错误 fail-fast，不猜。
- **配额**：`db_import:` 段（全局并发 4 / 每主体 2 / max_rows 100 万 / max_bytes
  512MiB / default_batch_size 5000 / TTL 24h，装配期 validate fail-loud）；导入与
  导出配额互相独立。`db.import.start/done/failed/cancelled` 全量落审计。
- **验证**：500k×10 CSV 全链路实测 PG 1.8s / MySQL 3.3s（预算 <60s）；三腿 env-gated
  （`OJ_TEST_PG` / `OJ_TEST_MYSQL`：性能 / upsert 幂等 / 批间取消已提交保留）。

**fix（v0.1.115 内，whole-branch 评审一轮修复）**：

- **CSV 引号内换行后续记录静默损坏（Critical）**：`read_record` 切片只排除单个终止
  `\n`，四个推进点误加 `phys`（嵌入换行数）——引号内换行记录后的首字节被吞。修推进 =
  `rec.len()+1`；补「quoted-newline 记录后还有记录」的解析器/blob 全链路腿。
- **max_bytes 读中强制（防 OOM）**：blob 源 fill/逐行读按窗口累计检查，超限即拒
  （点名 `max_bytes`）——此前无换行巨记录会缓冲到 EOF 才可能触发配额。
- **sqlite 批收敛变量上限 32766**：`batch_rows` 方言感知（sqlite `32766/列数`，
  PG/MySQL 65535）——7 列宽表默认批 5000 行 = 35000 变量超 sqlite 上限必炸。
- **upsert 脏标识符 panic → Err**：未登记表的列/键是用户串，`quote_ident` 失败
  （空/控制字符）在 `pg_on_conflict`/`mysql_on_dup` 处由 `.expect()` 改为落 Err——
  原行为 panic 在 spawned consumer 里 = 任务永卡 running + 配额槽泄漏。

## v0.1.114

**feat（db，REQ-11 非流式取消与执行进度全交付）**：

- **G1 回调面**：`db.query`/`db.exec` 的 `opts` 新增 `onOpen(executionId)` 与
  `onProgress(ev)`。带任一回调即走 begin/poll/take 登记模型（`exec_…` 执行 id 跨请求
  可取消）；`onProgress` 事件 `{phase, elapsedMs, rows?}`，相位 `sent`（语句已下推）→
  `fetching`（首批行回）→ `done`（恒发一次，必含行数/受影响数）。节流：同相位 100ms
  内最多一次；`onOpen` 抛异常只记 warn、不杀执行。
- **G2 挂断即取消**：HTTP 客户端断开（真 FIN）→ serve 层的 DisconnectGuard 按
  本次请求的 cancel token 调 `ExecRegistry::cancel_by_token` 尽力取消在飞执行。
  被挂断的执行体是独立 spawn 任务（不随 handler future 消亡），取消经
  `notify_waiters` 全量唤醒。语义为**尽力而为**：已提交的结果不写回（客户端已走），
  in-flight 语句尽量真杀。
- **G3 流式进度**：`db.stream` 的 `opts` 新增 `onProgress({rows, bytes, elapsedMs})`
  （100ms 节流；`bytes` 为在飞已计量字节，可随时查）。
- **`db.cancel` 受理池执行**：`executionId` 现可来自 `db.query`/`db.exec` 的
  `opts.onOpen`（此前只覆盖 `db.stream`）。池执行取消走真杀路径——pg
  `pg_cancel_backend` / mysql `KILL QUERY`（= 连接关闭级语义：被取消的连接报废、
  绝不回池，池瞬时补员）；sqlite 无服务端语句 = 客户端早停（category 仍
  `OJ_DB_CANCELLED`）。新错误码 `OJ_DB_CANCELLED`（`retryable=false`、
  `sessionDisposition=close`）与 `OJ_DB_TIMEOUT`（`retryable=true`）区分。
- **插件轴可取消（零 ABI）**：宿主侧 `FfiDataAccessor::query_cancelable` 复用既有
  stream vtable 实现取消（drop 行流 → `stream_cancel` 真杀）。限制：插件轴
  `exec_cancelable`（DML 真杀）不可达 → ABI 13 车。

## v0.1.113

**feat（db.ddlDiff，REQ-09 剩余收口）**：

- **建表保真（§4.2）**：`to` 顶层新增 `partitionBy`（文本，原样拼到 `)` 之后，两方言）
  与 `options`（仅 MySQL：`engine`/`charset`/`collate`/`comment` 四键固定序，
  comment 单引号翻倍；PG 出现 → 参数错误）。与 `catalog("ddl")` 互为逆运算
  （PG 拼接器 `PARTITION BY` 段 v0.1.109 已交付，本批补逆运算真库验证腿）。
  **修复**：create 路径不再渲染 `FIRST`/`AFTER`（ALTER 专属语法曾使 CREATE TABLE
  不可重放）；MySQL 表选项排在分区定义之前。
- **分区/表选项变更显式报错（§4.3）**：`from != null` 时 partitionBy/options 有差异
  → 结构化 `OJ_DB_UNSUPPORTED`（`capability="ddl_diff_partition"` /
  `"ddl_diff_table_options"`），fail-fast 不出半截 statements。
- **非表对象（§4.4）**：`objectType` 扩 `"view" | "index" | "sequence" | "routine" |
  "trigger"`——view 支持 create / definition 文本 diff（PG `CREATE OR REPLACE VIEW` /
  MySQL `ALTER VIEW`，挂 `diff.definition`）/ drop；其余四型 create（definition 原样）
  + drop 只做两头（MySQL index drop 需 `from.table`；routine drop 按 `from.type` +
  `from.args` 签名）。definition 走语句体校验（NUL/限 64 KiB，不拒 `;`/换行）。
- **表改名（§4.1 缺口）**：spec 顶层 `previousName` → `ALTER TABLE old RENAME TO new`
  恒首条（两方言同词法），`diff.renamed` 表级挂点恒在；schema 段两段引用；
  与列级 previousName 互不干扰。
- **table 的 `to:null`** 由静默零语句改参数错误（fail-loud）。

**限制登记**：MySQL 分区 DDL 不受 prepared 协议支持——`db.exec` 重放含分区的建表
语句会 1064，须走迁移/raw 执行通道。

## v0.1.112

**breaking（db 插件）**：REQ-07b 二进制列恒定 cellenv 信封——PG `BYTEA`（池/流式/Any
三路）与 MySQL `BLOB`/`BINARY`/`VARBINARY` 家族**含合法 UTF-8 内容**一律输出
`$<type>:<base64>`（如 `$bytea:aGVsbG8=`），不再回退可读的 lossy 裸串。消费方用
`X-OJ-Degraded` 头 / `exportStatus.degraded` 判定降级列，或按 `$<type>:` 前缀解
base64。TEXT 列行为不变（MySQL 判别依据：binary charset 拒 String 解码，TEXT 永不
落入二进制臂；MySQL Any 路径维持原状）。

**feat（db.catalog）**：

- **REQ-13 rename**：`db.ddlDiff` 的 `to.columns[].previousName` 产出
  `RENAME COLUMN`（PG/MySQL 8.0+），改名不动数据；六类边界报错（找不到/一对多/
  目标冲突/占用旧名/互换/同名跳过），同型一删一增给 `warnings`（疑似改名，数据会
  丢失）；`diff.columns.renamed` 恒在；索引/约束成员随改名自动对齐。
- **KILL 分类**：`KILL` 语句在 db 策略中归为 Write（原落默认同级只读面）。
- **REQ-10 一期**：新 kind `processlist` / `users` / `roles`（全实例/全库语义，
  **拒绝 scope**，`forSchema(...)` 下报 `OJ_DB_UNSUPPORTED(for_schema)`）。
- **REQ-08 一期**：`routines` 元数据补全（`args`/`returns`/`language`/`volatility`
  归一/`securityDefiner`/`comment`）；`catalog("ddl", name)` 对象路由——PG 例程
  回退 `pg_get_functiondef` + 视图 DDL 补壳（`CREATE [OR REPLACE] VIEW`），MySQL
  按对象类型选 SHOW 动词（含 Function/Procedure）；新 kind `triggers`
  （`{name,table,timing,events,body,order,enabled}`，PG timing/events 从定义文本
  令牌扫）。
- **truncated 信令**：catalog 信封新增 `truncated` 旗标（行数超 1000 上限时为
  true，截断不静默）。

**feat（schema 定向，REQ-09-2）**：`db.ddlDiff` spec 新增可选 `schema` 段——表引用
渲染为 `"schema"."name"` / `` `schema`.`name` ``（diff 输出键仍裸名）；
MySQL `db.forSchema(s).catalog("ddl", t)` 放开（两段白名单内联，其余 kind 的
scope 拒绝语义不变；跨库视图类型探测回退 TABLE 动词 → MySQL 报错 fail-loud）。

**fix（db.ddlDiff，评审 minors 收敛）**：

- 疑似改名 `warnings` 按 removed 列聚类——多列同型一删一增时一列一条（列名全部同
  型新增候选），不再发 N×M 叉积。
- `catalog()` item 形态 match 改穷尽守卫（新增 catalog kind 漏 shape 臂编译失败）。
- rename + 改类型组合补真库重放回归（RENAME 在先、变更语句用新名、数据保留）。

## v0.1.111

**fix（db 内省）**：BUG-02 MySQL `catalog("constraints")` 跨表串味修复——
`key_column_usage` JOIN 补 `kcu.table_name = tc.table_name`。MySQL 全库主键约束同名
`PRIMARY`，缺该条件时任意表的约束列会聚合**全库（乃至被 scope 异库）同名约束的列**
（结构对比/编辑读到错误结构）。一行修复 + 守卫测试 + env-gated 真库回归。

**feat（db 插件/宿主）**：REQ-07a 未解码类型降级契约（spec
`docs/superpowers/specs/2026-10-30-dbx-gap-triage-design.md`）：

- PG 未覆盖类型（`inet` / `cidr` / `macaddr` / `interval` / `money` / `point` 等）
  不再**整条查询 400**：按**列声明类型**降级为 `$<type>:<base64>` 前缀标量（type 名
  小写；base64 = 协议原始字节，可逆）。池 / 流式 / 事务三路同一形态。
- 语句级**权威降级清单**：查询响应 `X-OJ-Degraded` 头（按 `{col,type}` 去重；
  `db.query` 裸 SQL 与构造器两路都发；干净结果不打头）；导出任务 `exportStatus`
  新增 `degraded` 字段（干净导出为 `[]`）。消费方判定降级列**只看头/字段**——前缀
  只是单元格编码，TEXT 字面量可能撞前缀。
- 红线不变：原始字节也拿不到（sqlx 不暴露出口的窄场景）仍 `undecodable_column`
  整行报错，**绝不产空信封**。
- **MySQL 侧维持 fail-loud**（`GEOMETRY` 家族仍报 `does not decode yet` + cast 提示）：
  sqlx-mysql 0.9 将 `MySqlValueRef::as_bytes` 收为 `pub(crate)`，插件侧无公开原始字节
  出口，降级待上游恢复或后续机制（裁决记录见上述 spec 评审）。
- 边界：流式 `db.stream` 的降级汇总暂不外发（随 REQ-07b）；Any/sqlite 路径语义不变
  （sqlite 无未解码类型）。

## v0.1.110

**feat（serve/oj）**：MCP 双线路 + 裸 JSON-RPC——OpenAPI 一键出 agent 接口
（spec 2026-10-30，评审 R1–R9）：

- **线路 B（serve 内建，随路由表自动反映）**：`server.mcp.enabled: true` → 挂
  `{base}/mcp`（MCP streamable HTTP，stateless 子集：initialize 协议协商 /
  ping / tools/list / tools/call；通知 → 202 空响应；batch → -32600；
  `Accept: */*` → 406；非 JSON Content-Type → 415；体超 `server.max_upload` → 413；
  非法 JSON → -32700）。`server.rpc.enabled: true` → 挂 `{base}/rpc`
  （裸 JSON-RPC 2.0：method = operationId，业务错误为 error 对象且 code 取业务码）。
  两条端点均默认关闭；动态加入的模块**无需重跑**——端点每次请求读活路由表。
- **线路 A（离线 codegen，零依赖分发）**：`oj mcp [-c config] [-d dir] [-o mcp/mcp-server.js]`
  渲染自包含 Node.js stdio MCP server（NDJSON；内嵌 tool 数组 + dispatch 表 +
  spec_hash；env 注入 `OJ_BASE`/`OJ_TOKEN`/`OJ_TENANT`）。路由变更后须重新生成
  （文件型分发，不自动跟随）。smoke 用例 env-gated：`OJ_E2E_NODE=1`。
- **共享核心**：`oj openapi` 的生成本体迁入 `serve::openapi`（字节级不变，
  `--check` 漂移门禁不受影响）；tool 净化（`[^a-zA-Z0-9_-]`→`_`，>64 截断 +
  fnv 后缀）、净化后唯一性、inputSchema 拼装（path 恒必填 / body 键 / 任意深度
  `$ref` → fail-fast）、GET readOnlyHint / DELETE destructiveHint 标注——
  两线路消费同一份实现。tool 名 = 净化后的 operationId；未声明契约的端点在
  description 标注 `(no declared input contract — inspect source)`。
- **结果映射**：envelope `code==0` → `content` + `structuredContent`（= data）；
  `code!=0` → `isError:true` + 业务 msg（HTTP 200，**不**是 JSON-RPC error）；
  非 envelope → 原样 text；SSE/stream → isError「streaming endpoint, not
  supported via MCP」（不缓冲）；解析从不 gate 在 HTTP 状态码。`/rpc` 变体：
  业务错误为 JSON-RPC error 对象。
- **配置面**（`server:` 段）：`mcp: { enabled, modules?, allow_anonymous? }`、
  `rpc: { enabled }`。`mcp.enabled && 无 auth 插件 && !allow_anonymous` → 启动
  fail-fast（绝不静默暴露匿名 catalog）；`modules` 白名单 fail-closed（无交集 =
  空列表，不回落全集）；端点 admit 按各 tool 自身路径粒度（不摊平）。
- **安全硬化（R9）**：3xx `redirect:"manual"` 当错误；非 localhost `http://`
  → stderr 明文 Bearer 警告；租户头名（非密钥）自 config 内嵌进线路 A 产物，
  值取 `OJ_TENANT` env；路径参数单段 `encodeURIComponent`（`/` 走私正确 miss）、
  catch-all `{*x}` 原样插入；`sample/` 不带 `allow_anonymous`（手工冒烟需 token）。
- **fix（v0.1.110 终审一轮）**：
  - inputSchema 与 arguments 形状同构（终审 blocker）：schema 改为嵌套三键
    `path`/`query`/`body`（键内 required 随通道），不再平铺公布——client 按
    tools/list 发的参数此前在执行侧找不到而 -32602。
  - 线路 A catch-all 逐段编码（终审 major）：原样插入会让 `..`/`?` 经 URL
    归一化逃出 tool 前缀或走私 query。
  - `server.rpc.allow_anonymous`（终审 major）：/rpc 与 /mcp 共用执行链，
    auth fail-fast 门控口径对齐。
  - `Capture.raw` 标志（终审 major）：`json.raw` 响应豁免信封检测——裸业务
    数据恰好带 code/msg/data 键不再被误判成错误信封（MCP isError / RPC
    error code 取业务码两类误判一并消除）。
  - modules 白名单防静态遮蔽（终审 major）：catch-all tool 填充后 lookup
    命中行必须即本 tool 的行，否则 -32603。
  - 杂项：Accept 媒体类型精确比对（jsonx 不再误放）；组帧校验 jsonrpc=="2.0"
    与 method 存在（-32600）；A 侧 id 回显不误吞 0/""；占位符替换顺序
    （token 先行）；hop-by-hop/content-length/host 头不进 handler 面；
    A/B is_envelope 同口径（data 键必在）；/rpc 文档示例补 accept 头；
    「活路由表」措辞精确化（dev 裸新增目录不进 RouteTable）。
- **e2e/单测**：serve 18 单测 + oj e2e 6 条（默认 404 门/拒启/list/call 全流/
  isError/白名单 fail-closed/rpc 对parity）+ 渲染单测 6 条 + stdio 冒烟 1 条。
  修复 e2e 抓出的 `fill_path` 回归（无参模板 + 缺省 path 对象误 -32602）。

## v0.1.109

**feat（db）**：U-14 DDL 生成（正向 + 反向，dbx PR-2/PR-9 解锁）：

- 正向：`db.catalog("ddl", table)` 激活两方言——MySQL 走 `SHOW CREATE TABLE`
  （零内联铁律的唯一成文例外；scoped `forSchema` 模式显式 `OJ_DB_UNSUPPORTED`
  capability=`for_schema`，先例不破坏）；PG 先 relkind 探测再分派：视图/物化视图
  行为钉死（`pg_get_viewdef` 原样信封）、普通表走**拼接器**（pg_class 后 5 查询：
  列含 identity/生成列、约束、索引、列注释、表注释；serial 还原为
  `CREATE SEQUENCE IF NOT EXISTS` + `OWNED BY`，identity 渲染
  `GENERATED ALWAYS/BY DEFAULT AS IDENTITY`），序列等其余对象 → 空结果。
  拼接器 30s 整体预算（`STITCH_BUDGET_MS`）；行数触顶 → `OJ_DB_CAPACITY`，
  拒绝产出不完整 DDL。
- 反向：`db.ddlDiff(spec)`——`{objectType:"table", name, from, to}` →
  `{diff, statements}`。**纯渲染器，零 DB I/O**；执行仍走 `db.exec` + `allow_ddl`。
  结构化 diff 四维（columns/constraints/indexes/foreignKeys × added/removed/changed），
  statements 有序可重放：DROP（FK→约束→索引→列）→ 列变更 → ADD → 约束/索引 → FK 最后。
  维度字段**缺省 = 不参与 diff；空数组 = DROP 全量**（省略 `indexes` 绝不生成
  DROP INDEX 全家桶）。from = null → CREATE TABLE（主键内联）。
- 方言差异：PG 改类型产 `USING col::type`；MySQL 位置差产 `AFTER`/`FIRST`
  （PG 无列位置 DDL → 忽略）；MySQL COMMENT 内联 MODIFY、PG 走
  `COMMENT ON COLUMN`；identity 列跳过 default 文本比对。
- 注入防线：标识符只做方言引号 + 翻倍（**不复用** charset 白名单；NUL/控制字符拒）；
  verbatim 片段（nativeType/default/definition）拒含 `;`。
- sqlite / 未知方言 → 结构化 `OJ_DB_UNSUPPORTED`（capability=`ddl_diff`），不回落。

**fix（db，终审一轮）**：`db.ddlDiff` 数据安全与重放口径加固——

- 列维度任一端缺省 = 不参与 diff（此前缺省端被当空表 → 全量 ADD/DROP COLUMN，毁表面）。
- 同名 changed 约束 / 索引 / 外键：先 DROP 再 ADD（此前只 ADD，重放撞已存在对象必炸）；
  MySQL 约束 DROP 按类型分派（pk → DROP PRIMARY KEY；uq → DROP INDEX；ck → DROP CHECK）。
- identity 翻转出 changed（field=`identity`）+ PG `ADD/DROP IDENTITY` 语句；identity 为
  PG 专属，MySQL 结构里出现 → 参数错误（不产非法 SQL）。
- 列名 / 索引组成列名 NUL/控制字符 → 参数错误（parse 期校验，不许落成裸标识符）。
- 建表路径（from = null）diff 形状与 alter 路径一致（四维 added/removed/changed）。
- PG 分区表（relkind 'p'）ddl 附 `PARTITION BY`（pg_get_partkeydef 尽力而为，子分区不产出）。

## v0.1.108

**feat（db）**：`db.explain(sql, params?, opts?)`——G3 跨方言执行计划归一（dbx PR-1 解锁）：

- 返回 `{ plan: PlanNode }` 归一节点树：`category`（scan/join/aggregate/sort/other，宿主侧
  枚举，前端渲染选图标/着色）、`operation`、`relation`、`accessPath`、`cost{startup,total}`
  （字段级 null）、`rowsEstimate`、`width`（MySQL 恒 null）、`extra`（PG 全部谓词字段 /
  MySQL used_key_parts/ref/filtered/attached_condition）、`children`。
- 实现 = **同一条通路**：内层 SQL 剥 EXPLAIN 前缀先过租户守卫（Deny 模式 fail-closed 补偿，
  静态钉死）→ 方言分派 → 复用 `db.query` 原函数（守卫/配额/trace/session 零复制，
  `opts.timeoutMs` 与 db.query 同口径）。
- PG 用**文本计划**（真机实测：`EXPLAIN (FORMAT JSON)` 的 json 输出列 sqlx Any 驱动不解，
  有/无参数同样报错），Rust 解析缩进树；MySQL 用 `FORMAT=JSON` 通用容器 walker
  （单表/UNION/GROUP BY/nested_loop 真机样本钉死，禁特判）。
- 真机实测（oj-test PG16 / MySQL 8.4）：两方言带参 EXPLAIN 均可用——预写的
  「params×mysql 结构化回落」不启用。
- sqlite / 未知方言 → 结构化 `OJ_DB_UNSUPPORTED`（capability=`explain`），不回落不静默。
- 无 ANALYZE 由构造保证（前缀是宿主常量），EXPLAIN 非 ANALYZE 不执行内层语句。

## v0.1.107

**fix（db）**：PG 显式 schema 作用域（`db.forSchema(name).listIndexes/listForeignKeys` 等）
下 scoped 内省**静默返回空**——`scoped_sql` 改写后 scope 占位符不再是第一个 `?`，而调用方
`params.insert(0, scope)` 恒绑首位：scope 被错绑到表名位、真表名绑到 schema 位，查询恒空。
MySQL 常量范围谓词本就在表名 `?` 之前故不受影响，仅 PG 命中：

- 根因修复：5 个 PG 常量的 WHERE 谓词对调，范围谓词（`n.nspname = current_schema()`）
  一律先于表名 `?`（AND 可交换，语义不变）——L2 的 Indexes / ForeignKeys + catalog 的
  Ddl / Comment / Constraints（后三件缺陷单未列，同根因一并修）；
- `scoped_sql` 文档明示「scope 占位符恒为第一个 `?`」是调用方硬契约；
- 新增静态守卫 `scope_predicate_precedes_first_param`：凡带参数位的非 sqlite 内视常量，
  范围谓词必须先于第一个 `?` 出现（离线钉死，防回归）；
- env-gated 真库矩阵腿 `list_indexes_and_foreign_keys_real_pg_mysql` 扩 scoped 段：
  独立 schema/库建同构表，断言 forSchema 下索引/外键形状（未设 DSN skip 并诚实登记）。

## v0.1.106

（注：v0.1.106 tag 已推，但其 release run 在平台构建中被取消、npm 未发布；以下内容
以 v0.1.107 为首个实际发布载体。）

**fix（db）**：`db.listIndexes` / `db.listForeignKeys` 在真实 MySQL / PostgreSQL 上必现语法
错误——内省 SQL 的投影别名未按方言转义保留字：

- PG 索引变体误用 MySQL 风格反引号（PG 不认），改为双引号 `"unique"` / `"primary"` /
  `"column"`；
- MySQL 索引/外键变体的保留字别名 `column` 补反引号；PG 外键变体的 `column` 补双引号；
- 同类隐患一并修掉：catalog `constraints` 的 MySQL / PG 变体同样裸投影 `column`；
- 别名键名保持不变（下游按 `column` / `unique` / `primary` 读取）；
- 新增静态守卫 `reserved_word_aliases_quoted_per_dialect`：PG 变体不得含反引号、保留字
  别名须被 `"` 包裹，MySQL 变体须被 `` ` `` 包裹（CI 无真实 PG/MySQL 的离线防线）；
- 新增 env-gated 真库矩阵腿 `list_indexes_and_foreign_keys_real_pg_mysql`
  （`src/bridge/db_tests.rs`，设 `OJ_TEST_PG` / `OJ_TEST_MYSQL` 时跑，未设 skip 并诚实登记）。

**fix（CI）**：`scripts/npm-publish.sh` 发布后置信的 tarball 文件清单断言补退避 retry
（8 次、与元数据同款节奏）。v0.1.105 发布实证：publish 后 ~4 分钟元数据已可见、tarball
仍 404 致整个 job 假红（包实际发布成功，重跑验证腿才转绿）。retry 后此 flake 不再阻塞发版。

## v0.1.105

**上游 REQ-04 处置（U-17 批；需求源 `oj-dbx/docs/upstream`）——库/schema 层内省：
清单两件 + forSchema 只读受限视图**：

- **`db.listSchemas(prefix?)` / `db.listDatabases(prefix?)`**：跨方言同构
  `{name, owner?, isDefault?, comment?}`（可选键 NULL 不落键）。系统目录过滤由
  平台统一口径（mysql 滤 `information_schema`/`mysql`/`performance_schema`/`sys`；
  pg schema 滤 `pg_catalog`/`pg_toast%`/`information_schema`；pg database 滤模板库）；
  账号级可见性跟随 DB 账号自身权限模型（成文差异）。mysql 两腿同源（schema≡
  database）；sqlite 给 `PRAGMA database_list` 实际项（main + attached，TVF 形态
  投影 isDefault）；pg database 清单经集群共享目录 `pg_database` 由任意库连出——
  **不换连接即可拿到名字**。prefix 过滤 Rust 侧 `starts_with`（清单基数天然小）。
- **`db.forSchema(name)` 受限视图（REQ-04 §5.2 方案 B）**：只读内视五件
  （listTables/listColumns/listIndexes/listForeignKeys/catalog），**无
  query/exec/stream**；池面 only（无 tx/session 变体，成文）。机制 =
  `introspect::scoped_sql` 把内视 SQL 的范围谓词 `DATABASE()` /
  `current_schema()` 改写为绑定参数（scope 值前置进参数数组）——**零 ABI**，
  插件轴零改动免费获得。sqlite 无 schema 概念 → 各件结构化
  `OJ_DB_UNSUPPORTED`（capability=`for_schema`）；mysql SHOW 例外（Ddl）在
  scoped 模式显式 unsupported（不接受绑定参数，不内联 schema 名）；pg 的
  `forDatabase` 视图同为 unsupported（capability=`for_database`——database =
  独立连接，物理不可行，「一连接=一库」边界成文）。scope 名只走绑定参数，
  允许 `.`（库名含点合法）；畸形（>128 / 控制字符）→ 空结果（不报错不泄漏，
  与表名畸形同口径）。
- **安全链与既有内视面同**：`granted_only` 授权维、known 方言门控（未知方言
  结构化 unsupported 点名能力）、`MAX_ROWS` 截断、trace 脱敏、占位符统一改写。
  env-gated 真库矩阵腿（pg/mysql 双容器）一次全绿：跨 schema/库取表、系统目录
  过滤、isDefault、schema≡database 同源、畸形 scope 空结果。
- **源码拆分（同版顺手债）**：`db.rs`（4333 行）按职责拆为
  `db.rs`（核：方言类型/解析/trace 管线，617 行）+ `db_tx.rs` / `db_query.rs` /
  `db_stream.rs` / `db_introspect.rs` / `db_seq.rs`；测试整体移 `db_tests.rs`
  （照 `query_tests.rs` 先例，纯移动零行为变更，920 例全绿）。
- **类型面**：`SchemaInfo`/`DatabaseInfo`/`IntrospectScope` 三类型 +
  `DBInstance.listSchemas/listDatabases/forSchema` 声明入 `global.d.ts` 的
  `declare global`（业务可点名）；顺带修复 `ColumnInfo`/`IndexInfo`/
  `ForeignKeyInfo` 原在模块作用域、业务代码点名即 TS2304 的潜在债。
  tsc 锚 `schemaListingUsage`。

## v0.1.104

**U-18 / REQ-03 任务式导出（批次 3；需求源 `oj-dbx/docs/upstream`，设计 §3）**：

- **`db.export` / `db.exportStatus` / `db.exportCancel` 三件**：发起即返 `{taskId}`
  （同步开游标 + 登记，查询下推异步——大结果集 200ms 内回执）；新的 Rust 自驱消费任务
  drain 游标，csv（BOM/引号转义/NULL，行尾恒定 `\r\n`）/ jsonl（行 JSON）逐块
  `put_stream_chunk` 落 blob；泵每 256 行 yield 节流，防 current_thread 运行时饿死
  JS isolate。`exportStatus` = `{taskId, state: running|done|failed|cancelled, rows,
  bytes, truncated, truncatedReason, startedAtMs, finishedAtMs, error, blobKey}`。
- **双轨闸**：`maxBytes` 超限 → **failed**（错误，不静默截断，半成品 put_stream_abort
  清——防 s3 orphan parts）；`max_rows` 策略截断 → **done + `truncated:true` +
  `truncatedReason:"max_rows"`**（策略可见化，与查询 X-OJ-Row-Limit 同哲学）。
- **配额**：全局并发 4 / 每主体 2（`db_export:` 段可调，装配期 validate fail-loud
  点名键），错误文案区分「global / per-subject 满」；`put_stream` 回落路径（插件缺
  流式）整段缓冲硬顶 128 MiB（< max_bytes 校验）。导出与 db.query 同门过 db_access
  判权；不吃语句超时（长任务语义，成文）。
- **产物与回收（零 ABI）**：key = `export/<taskId>.<ext>`（随机不可预测）；TTL 24h
  自 `put_stream_open` 起算（崩溃半成品可扫），宿主 tokio interval 清扫器按台账年龄
  删（live 任务 key 豁免）；`fileName` 存 sidecar，local 首方下载带
  Content-Disposition 原名（s3 腿尽力——无此元数据，成文差异）。
- **安全语义**：taskId 内嵌 boot tag——重启后旧 id 一律 **not found**（不 failed，
  防误读为 SQL 错；跨重启恢复为有意裁剪）；他人 id 不可见（bearer 语义，日志/错误
  只出前 8 字符）；发起/终态落审计事件（主体/tenant/alias/rows/bytes/终态，SQL 全文
  不入审计）。
- 新模块 `src/bridge/db_export.rs`（ExportRegistry 壳照 ExecRegistry：状态机 + 归属 +
  配额 + TTL 台账）+ blob 轴两个默认 no-op 元数据方法（`filename` /
  `put_stream_filename` / `set_filename`，local 覆盖，s3 天然回落）。

## v0.1.103

**上游 REQ-05 处置（U-18 批次 2；需求源 `oj-dbx/docs/upstream`）——慢查询护栏与结果集大小闸 GA**：

- **语句级超时**：`db.access` 新增 `statement_timeout_ms`（0/超 1h 拒，点名键）；裸 SQL
  调用侧第三参 `{timeoutMs}` 只能**收紧**配置值（放宽 → `OJ_DB_CAPACITY` 点名
  `statement_timeout_ms`，`data={configured_ms,requested_ms,capability}`）。宿主侧
  `tokio::time::timeout` 竞速，零 ABI 变更。覆盖 `db.query` / `db.exec` / `db.stream` /
  `db.table()` 构造器全路径；超时 → 结构化 `OJ_DB_TIMEOUT`（`retryable`、`sessionDisposition:
  close`、`data={alias,timeout_ms,cancelled}`）。**事务面**：仅 `db.session` 附挂会话超时
  的语句竞速（到期 `kill_attached`）；plain `db.tx` 不叠语句超时（连接状态不可知，
  文档成文）。
- **`max_result_bytes` + `on_exceed: fail|truncate`**：行 **JSON 编码字节**计量
  （严于线上字节、确定性可测）。fail（缺省）→ 结构化 `OJ_DB_CAPACITY`；truncate →
  `X-OJ-Result-Truncated: counted` 头 + `db.stream` 的 `it.info()` =
  `{rows, bytes, truncated}` 显式信令（close 前快照）。SqlxAccessor 边拉边计真早停；
  插件轴缺省事后计量。
- **`data.cancelled` 诚实口径**：sqlite 内置 = `true`（真早停）；网络型方言 = `false`
  （内置 sqlx 的 pg/mysql DSN 与插件轴同口径：宿主弃 future ≠ 服务端取消，真取消 =
  ABI 13 车）。pg/mysql 真库 env-gated 用例经 Apple container 亲跑双腿全绿。
- **架构边界成文**（api-manual §13 + SKILL 陷阱）：sqlite 同步步进饿死
  current_thread 定时器，deadline 只在让步点触发；网络型后端（mysql/pg 插件轴，
  I/O 驱动）准点。验收矩阵 env-gated（`OJ_TEST_PG` / `OJ_TEST_MYSQL`），本地 skip
  诚实登记。
- 新增 `db_quota` 纯原语模块（Quota / effective_timeout_ms / ByteMeter /
  race_statement / 结构化错误工厂），供批次 3（task-based export）复用。
- **真库跑出的存量修复**：sqlx Any 行解码补 `f32` 臂——pg `REAL` / mysql `FLOAT`
  （float4）在 sqlx 里是独立于 f64 的 TypeInfo，原探测链探不到即报
  `unsupported sqlite column type: REAL`（env-gated 真库腿首次亲跑暴露）。

## v0.1.102

**上游 REQ-01 + REQ-02 处置（U-18 批次 1；需求源 `oj-dbx/docs/upstream`）**：

- **route_timeouts 装配期校验（fail-fast）**：pattern 匹配不到任何已注册路由 → 拒启动并点名
  （保留路径 /health、/plugins 与 WS 挂载不经此机制；pattern 含 `{param}` 段 → 拒，请用
  `*`/`**`）；每次装配（含热更）生效。**粒度成文**：看门狗 25ms 轮询，短于 ~25ms 的 timeout
  不保证精确。**边界成文**：管得住 JS 忙循环，已下推的慢语句跑完才 408——慢 SQL 护栏 =
  语句级真取消（REQ-05，下一批 GA 门禁）。新增 `RouteTable::patterns()` 访问器 +
  `validate_route_timeouts` 纯函数 + 三形态 e2e（408）+ 真装配拒启集成测试。
- **类型面补齐（REQ-02）**：`db.access`（DBAccessApi：grant/revoke）、`db.epoch(name)`、
  `json.stream/sse` 的 `fileName`/`disposition` 选项进 global.d.ts（能力运行时早已存在，
  类型漏声明致 TS2339）。**附带修复**：`audit`/`mgmt`/`secret` 曾声明在 `export {}` 模块
  作用域内——业务模块引用 TS2304（audit 自 v0.1.98 带病）；已移入 `declare global`。
- **db.client/access 返回真 Promise（REQ-06）**：`list` 运行期曾回裸数组（`.catch is not a
  function`）；`list/register/reRegister/delete/test` 与 `access.grant/revoke` 统一经
  dbSessionCall 包装为真 Promise（instanceof Promise、.catch/.finally 可链；其中六个此前
  已是真 Promise，此改统一形态），`has` 保持同步布尔。
- **防漂移门禁双腿**：① `sample/tests/globals.test.ts` 运行时 golden（无条件全局清单，
  业务模块形态裸引用——作用域事故第一现场即红）；② `sample/tests/type-usage.ts` tsc 用法
  测试（按文档写法逐一调用，声明缺失/漂移即红）。

**发版自查**：CHANGELOG 本节 + devkit 四件对齐（api-manual route_timeouts 行）+ xtask 归置 +
契约 10 绿 + 全门禁复绿后打标推送。

## v0.1.101

**U-10 运行期凭据轴（首批）**：`secret.seal/open` 全局对象（v0.1.101 面）。config `ENC[...]`
的同一套 X25519 + AES-256-GCM 信封开给运行期：`seal` 用部署公钥加密（公钥装配期加载：
`secrets.public_key_path`，缺省由私钥推导——零新增配置）；`open` 需部署私钥（私钥永不出
Rust 边界；seal-only 装配报 `no private key`）；每次 `open` 落 `SECRET_OPEN` 审计
（零凭据，`audit.query({kind:"SECRET_OPEN"})` 可查）；无密钥装配 fail-closed（报
`secret axis not configured`，绝不静默当明文）。同一明文两次 seal 密文不同（随机化，
不能拿密文判等）。文档：db-guide §11.9（新）、api-manual §13、SKILL 陷阱 3 条、
scenarios 场景 52、global.d.ts `declare const secret`。

**db_client 配额调整**：`max_per_owner` 缺省 8 → 32——per-owner 按 `registered_by` 计数，
单一管理员常占满全部登记，8 条即被卡死（评审 R-03/R-06）；示例配置 `max_entries` 16 → 64。
显式配置不受影响（升级注意：依赖旧缺省 8 的部署行为收紧为 32——只会更宽松）。

**global.d.ts 整理**：全文去版本演进叙述（`（v0.1.NN）`/U-/G9/ABI 标签全数剥离，
只留核心功能契约与陷阱）+ 十段分区横幅 + 重复注释去重（ldap 下线说明三处归一、
yaml/sso/server/crypto 双写收敛、`asTenant` 错位文档归位）；1161 → 1108 行，
tsc `--strict` 校验通过。

**Windows CI 修复**：`db_exec` / `db_session` 测试助手改经全仓唯一 DSN 归一入口
（`DbBackendRegistry::connect`）——手拼 `sqlite://` 直喂 sqlx 会被 Url 解析吞掉绝对路径
（Windows 盘符成 host）→ `SQLITE_CANTOPEN (code 14)`。

## v0.1.100

**dbx Web 对齐 P1/P2 第一批**：U-11（连接级能力探测）+ U-14 批 a（catalog 内省）+
U-15 M1（管理面 connector 宿主面）。设计稿与三路评审处置：
`docs/plans/2026-10-28-u11-…` / `-u14-…` / `-u15-…`；执行跟踪 `…-p12-execution-plan.md`。
U-16 维持不立项（部署级隧道 recipe 文档已交付 `docs/devkit/deploy-tunnel-recipe.md`）。
**零 ABI 变更**（12 保持）。

**合并审查修订**（三路复审 diff 后「修复后放行」，约 20 条全处置）：`mgmt.call` 门禁前置 +
未声明 op 统一结构化 `OJ_DB_UNSUPPORTED`（弃虚构 `OJ_MGMT_UNSUPPORTED`）；register 插入
失败补 `__disconnect__`；call_error 入审计；装配 disabled+axes warn；能力矩阵纠错（**pg
有原生 sequences**）；mysql ddl `name` 空串回落；constraints 词表统一 pk/uq/ck；开放方言
`db.catalog` 命名用例；文档四件同步（场景 51 / global.d.ts / mgmt 红线）。

### feat(db_client) — U-11

- `db.client.list` / `register` / `test` 透出 **`serverVersion` / `probedAtMs`**：connect 后
  一条版本查询（mysql/pg `select version()`、sqlite `select sqlite_version()`），
  **3s 超时 + 失败降级 None**（探测是观测增强不是登记门）；开放方言跳过；静态库不透出。
  主力消费者是内省 golden 快照定位键（U-14）。

### feat(db) — U-14 批 a

- 新增 **`db.catalog(kind, arg?)`**：目录类内省，信封 `{kind, dialect, items}`（L2 三件
  listColumns/Indexes/ForeignKeys 保持裸数组不动——两代约定）。kind：`views` / `routines` /
  `sequences` / `ddl` / `comment` / `constraints` / `stats`（行数上限 1000）。
- 能力矩阵（批 a）：sqlite 仅 views/ddl；mysql 全部（sequences 为 auto_increment 模拟，
  constraints 批 a 仅 PK/UQ）；pg 全部（sequences 原生）。**unsupported 报结构化
  `OJ_DB_UNSUPPORTED`，不静默**。
- mysql `SHOW CREATE` 是零内联铁律的唯一成文例外（白名单字符集 + 反引号转义）；
  静态守卫测试扩展到全部新 SQL 常量（`::text`/`current_schema()`/无 LIKE/参数位计数）。
- `granted_only` 授权链与 L2 同源；`stats` 只做估算（无 precise 全表扫描开关）。

### feat(mgmt) — U-15 M1（宿主面）

- 新增 `mgmt:` 配置段 + `globalThis.mgmt`（register/delete/list/has/call）。**特权面**：
  `mgmt.axes` 收编的泛型轴**不进 `axis()` 公开面**（特权旁路封堵——评审阻断①）；
  register/delete/非只读 call 走 `mgmt.allow`，只读 call/list 走 `mgmt.allow_read`
  （缺省复用 allow）；两档缺省 fail-closed。
- connector 契约（零 ABI，架在泛型传输上）：保留 op `__ops__`（能力表，**readOnly 为插件
  自报、宿主不可验证**——红线成文）/ `__connect__` / `__disconnect__`；未声明 op →
  结构化 `OJ_DB_UNSUPPORTED`（`e.data.capability` = op 名）。登记探活 fail-loud（ping
  失败 = 拒绝）。
- 审计 `MGMT_AUDIT`/`MGMT_DENY` 走 `audit::emit` 单一出口，全字段零凭据；
  per-connector 并发闸（4，满即拒不排队）；`max_entries`/`max_per_owner` 容量。
- 段改动归 `restart_pending`；`oj serve` 装配校验（0 值拒启 / allow 全缺拒启）。

### 已知限制（诚实登记）

- **U-15 M2（oj-mgmt-mongo 真 connector）未交付**——M1 仅有宿主面 + 测试用 mini connector
  契约覆盖；M2/M3（真 connector + 发版文档）另期。**登记后的惰性重探（`alive:false`
  两段式后半）未实现**——探活仅登记时 fail-loud 一次（评审锚 8 后半随 M2）。
- **`__connect__` args 含明文 DSN**（宿主审计零凭据，但 connector 侧日志须自行脱敏——
  db-guide §11.8 红线已登记）。
- U-14 批 b（triggers/partitions/types + sqlite 模拟）未交付；批 c 默认不排期。
- `mgmt.readOnly` 位不可验证（插件自报）——connector 须第一方。

## v0.1.99（未打标签）

**dbx Web 对齐 · G9（服务端防护门）**：三条防护门各自独立在 op 层生效；验收判据 = 前端绕不过
（不经任何方案包 handler、直接打 op 也拦得住）。设计文档
`docs/plans/2026-10-28-dbx-web-g9-op-gates.md`。**零 ABI/插件改动**。

### feat(db)

- **只读会话位**：`db.session.begin(name?, {readOnly: true})`——`TxSessionEntry.read_only`
  begin 时定死、不可变；该会话上 Write/DDL 在 op 层一律拒。两个入口都有门：attach 路径
  （`db.rs` query_impl/exec_impl）与显式 `db.session.query/exec`（`gate_session_sql`）。
  错误用 `BridgeError`（`category=unsupported`、`session_disposition=keep`、`retryable=false`）
  ——**信封语义正确**（G9 验收点：只读拒绝不判死会话，JS 面 `e.sessionDisposition === "keep"`）。
  summary 透出 `readOnly` 位。
- **危险语句确认门**：`db_access.<alias>.dangerous_confirm_token`（serde 缺省 None；空串
  装配期拒启）。配置后危险写（无 WHERE / 多表 / 恒真，既有分类器口径）一律要求请求头
  `x-oj-confirm` **逐字匹配**（键名大小写不敏感）；放行即每条落审计 `DB_DANGEROUS_CONFIRM`
  （U-9 单一出口，`audit.query` 可检索）。门在 `enforce==Off` 早退**之前**生效（两个入口：
  裸 SQL `check_access` 与构造器路径）——显式配 token 就是高于 off 的意志。
- **token 是 config 安全位**：运行期 `db.access.grant` 与模块 override 均不注入/覆盖
  （从基线策略透传），运行期无法绕过确认门。

### 已知限制（诚实登记）

- 「连接级」落到**会话级位**：真正的连接级 read_only（sqlite `mode=ro` / mysql
  `SET SESSION TRANSACTION READ ONLY` / pg `default_transaction_read_only`）在 sqlx 池与
  插件建连参数里，动它要碰插件/ABI——由 db_access 文本级 read_only（op 层先拒）+ 本期会话位
  双层覆盖；连接级硬保证仍是 DB 账号 GRANT（与 L1 既有口径一致，登记 db-guide）。

## v0.1.98（未打标签）

**dbx Web 对齐 · U-9（安全审计归一 + 可检索存储）**：四族散点 stderr 审计出口统一为单一事件
类型 + 单一 emit 出口；事件入进程内有界环形缓冲；新增 `audit.query(filter)` 检索/导出通道。
设计文档 `docs/plans/2026-10-28-dbx-web-u9-audit.md`。**零 ABI/插件改动**。

### feat(audit)

- **统一事件类型** `{tsMs, kind, user, tenant, module, source, alias, detail}`：零凭据
  （alias / 动作 / 前 8 字符 id；无 DSN 无密码）。覆盖 `DB_CLIENT_AUDIT`（register/delete/
  reRegister）、`DB_CLIENT_DENY`（U-7 配额/预算/拨号拒绝）、`DB_ACCESS_AUDIT`（grant/revoke）、
  `DB_SESSION_*`（begin/commit/rollback/TIMEOUT/TIMEOUT_ROLLBACK_FAILED/DISCARD/CLOSE_ERR）。
- **单一出口** `audit::emit`：db_session / client_db 全部事件构造方改走此出口；会话 reaper
  （后台、无 OpState）经 `TxSessionRegistry` 持有的存储克隆照常入库。
- **进程内环形存储**（`audit:` 段，`StableState.audit`，热更存活）：`max_entries`（缺省 2000，
  超限丢最旧）+ `retention_secs`（缺省 86400，超龄自动清理）双限；0 值装配期拒启。
- **`audit.query(filter)`**（全局对象）：`kind/user/tenant/alias/sinceMs/untilMs/limit` 各维
  可选（最新在前；limit 缺省 100、硬顶 1000）——检索即导出。读门 = `audit.allow`（每调用重判）。
- **配置段** `audit:`：`enabled` 缺省 true（零行为破坏——原本就打日志，现在多了有界存储）；
  `allow` 缺省不限制（事件进程内、零凭据），enabled 且不限制 → 装配期 **warn** 提示收紧。
  段改动归 `restart_pending`。

### changed

- **审计 stderr 行格式归一**：`DB_CLIENT_AUDIT:` / `DB_CLIENT_DENY:` / `DB_ACCESS_AUDIT:` /
  `DB_SESSION_*:` 散点前缀退役，统一为 `OJ_AUDIT: kind=<原前缀名> user=… tenant=… module=…
  source=… alias=… detail="…"`。**依赖旧前缀的日志解析器需要更新**（kind 字段保留原前缀名）。

### 已知限制（诚实登记）

- **存储不跨重启**（进程退出即清零）、**无防篡改**：PRD 的持久化/留存策略/防篡改需外部 sink
  （从 `audit::emit` 单一出口接），另期。
- **`SqlEvent`（sql_trace）不在审计轴**：per-request dev 画像（全量 SQL 入库不可控）；耗时/行数/
  成败继续走 `db.sqlProfile()`。边界写进 db-guide §11.7。

## v0.1.97（未打标签）

**dbx Web 对齐 · U-7（client 轴配额与预算）**：动态数据源三道闸 + 拨号守卫。设计文档
`docs/plans/2026-10-28-dbx-web-u7-client-quota.md`。**零 ABI/插件改动**（纯 host 侧 + 配置段）。

### feat(db_client)

- **`db_client.max_per_owner`（缺省 8）**：per-owner（registered_by）登记上限。锁内重判
  （防并发超额）；`delete` 释放名额；0 或 `> max_entries` 装配期 fail-loud 拒启动。
- **`db_client.max_streams`（缺省 32）**：动态库**全局**并发流预算——`op_db_stream_open`
  对动态别名 `try_acquire_owned` 占名额（满即拒、不排队，错误点名配置键）；permit 由 pump
  task 持有，随流结束（自然 / `signal` / `db.cancel` / close 任一路）自动释放。
- **拨号守卫**：`db.client.test` / `register` / `reRegister` 的 connect 统一 5s 拨号超时；
  同主体**连续 8 次 connect 失败**（含超时/认证失败）→ 锁退 60s，期间在**拨号之前**拒绝
  （防内网端口扫描），错误带 retry 秒数；成功一次清零。阈值/时长/超时为常量（登记于设计文档）。
- **`DB_CLIENT_DENY` 结构化拒绝日志**：配额 / 预算 / 拨号拒绝统一出口
  （action/reason/owner/alias），与 `DB_CLIENT_AUDIT` 同形态（U-9 归一时的出口之一）。

### 已知限制（诚实登记）

- **查询超时与结果集字节上限未覆盖**：raw `db.query` 平台级无查询超时（非 client 轴独有）；
  行数上限按别名配 `db_access.<name>.max_rows`。字节上限需平台级方案，另期。
- 锁退按 operator 串记账（无身份同入 `"-"` 桶）；认证成功但后续查询失败不记失败
  （scan 防护只盯拨号面）。

## v0.1.96

**dbx Web 对齐 · U-5（execution-id 跨请求取消）**：新增 `db.cancel(executionId)` —— 跨请求
停止流式查询（「请求 A 发起长导出、请求 B 点停止」）。设计文档
`docs/plans/2026-10-28-dbx-web-u5-execution-cancel.md`。
**不改 ABI_VERSION、不动插件**（纯 host 侧 + JS 全局）：取消 = 宿主级登记表路由到既有
`DbStreamShared.abort`，后端真取消链原样复用（pump 停止拉取 → `StreamCursorGuard::drop` →
插件 `stream_cancel`）。

### feat(db)

- **`db.cancel(executionId)`**：同一主体（tenant+user）的任意请求可取消 `db.stream` 开出的
  流式执行。重复取消**幂等**（同返回值 `{cancelled: true, alias}`）；未知/已结束/他人/畸形
  id 一律同一条 `execution exec_… not found`（不泄露存在性）；id 是 bearer 凭据，日志/错误
  只出前 8 字符（复用 `handle_core`）。
- **执行句柄发放**：`db.stream` 开流后经 `opts.onOpen(executionId)`（回调形态）或
  `it.executionId()`（异步迭代形态）给出 `exec_<4hex boot>_<32hex>` id。`op_db_stream_open`
  返回形状从裸 `f64` 变 `{id, executionId}`（JS 包装已适配，`v.id` 语义不变）。
- **取消后的发起方观感**：下一次拉取抛 `db stream exec_… was cancelled via db.cancel
  (cursor closed; rows already delivered are kept)` —— **报错而非静默 done**（消费方不得
  误以为数据取完）；已交付的行保留。后端效果：mysql `KILL QUERY` / pg `pg_cancel_backend`
  真取消，其余协作式（游标丢弃、连接回池）。
- **登记表** `src/bridge/db_exec.rs`（`ExecRegistry`，挂 `StableState.exec_sessions`）：
  进程级生命周期（热更存活，装配层注入同一 Arc，与 `tx_sessions` 同款）；无配置段（流本身
  已过 `db_access` 逐语句授权，取消判权只看归属主体）；登记项懒惰清扫（close 摘除 +
  open/cancel 顺带清 done 与超龄项，24h 硬顶），无后台 reaper。
- **与既有流内 abort 并存**：`AbortSignal` → `op_db_stream_abort` 路径不变。

### 已知限制（诚实登记）

- **只覆盖流式执行**：非流式 `db.query/exec` 无后端句柄，宿主侧取消只能丢 future（连接中途
  报废、服务端查询照跑）= 假取消，不做。长查询要可取消请改 `db.cancel` 可达的 `db.stream`。
  真覆盖需插件侧 one-shot 执行登记，随 ABI 演进另期。
- 流 close（自然结束/出错）后登记即摘，迟到的 cancel 与未知 id 同文案（登记单次性）。

## v0.1.95

**dbx Web 对齐 · L7（U-4 跨请求事务）**：新增 `db.session` —— 把事务从「一个请求」提升为
**进程内按 id 路由**的会话，多步表单 / 审批 / 批量导入确认不必挤进一个 handler。设计文档
`docs/plans/2026-10-28-dbx-web-l7-u4-cross-request-tx.md`（含四路评审 30 项处置表）。
**不改 ABI_VERSION**（纯 host 侧 + JS 全局），插件无需重建。

### feat(db)

- **`db.session`（跨请求事务会话）**：13 个方法 —— `begin(name?)` / `attach(id)` / `detach()` /
  `query(id, sql, params?)` / `exec(id, sql, params?)` / `commit(id)` / `rollback(id)` /
  `close(id)`（幂等收尾）/ `touch(id)`（只推空闲计时）/ `closeAll()` / `list()` / `info(id)` /
  `stats()`。`begin` 返回 `tx_<4hex boot>_<32hex>` **id**（不是句柄，走不了端口）；`attach(id)`
  之后 `db.query` / `db.exec` / `db.table()` 构造器 / `nextSeq` / `listTables` 与三个内省 op
  **全部**落到那条连接与那个事务上（复用既有 `Target::Tx` 分支，占位符改写 / 追踪 / 行数上限
  与 `db.tx` 逐项一致）。会话表挂在**进程级** `StableState`（`TxSessionRegistry`），因此
  **跨热更存活**；`db_session` 段改动归 `restart_pending`。
- **三道门**：`db_session.enabled` + `allow`（四维并集，**每个 op 重判** → 撤权即时生效）、
  既有 `db_access` 逐语句授权与风险分类、`require_identity`（默认 true，无 user/tenant 拒建）。
  **默认关**：不配这段等于能力不存在，`begin` 直接报错点名怎么开。
- **生命周期**：空闲 `idle_timeout_secs`（默认 300）/ 总寿命 `max_lifetime_secs`（默认 1800）
  到期 → reaper 先 `ROLLBACK`（5s 上限）再判死并摘表，日志 `DB_SESSION_TIMEOUT`；绑定会话的
  语句按剩余寿命 `timeout`，到点判死（连接状态不可信、不归还）；`db.client.delete` /
  `reRegister` 判死该别名全部会话（`DB_SESSION_DISCARD`）；**没有任何自动提交路径**。
- **容量与并发**：`max_sessions`（32）/ `max_per_owner`（8）双上限，先占位再建连（防并发超额）；
  满了**拒绝新会话，绝不驱逐他人会话**；同一 id 的并发 op 由 `tokio::sync::Mutex` 串行排队。
- **观测**：单一 `emit()` 出口（`DB_SESSION_TIMEOUT` / `DB_SESSION_TIMEOUT_ROLLBACK_FAILED` /
  `DB_SESSION_DISCARD` / `DB_SESSION_CLOSE_ERR`，带 tenant/user/alias/id 前缀/ops/age_ms），
  `stats()` 给 `active/maxSessions/timedOut/discarded/rejected/boot`。
- **共用件** `src/bridge/handle_core.rs`：`Owner` / `new_id` / `id_is_wellformed` / `id_prefix` /
  `expires_in` / `expired_reason` —— U-5（execution-id 取消）可直接复用，不建泛型表。

### fix(db)

- **sqlite 错误文案被脱敏成 `"***"`**（自 U-8 起）：`accessor_sqlx.rs` 对**每条**错误文本调
  `secret::redact`，而 `redact` 对「不含 `://` 的串」一律返回 `***` —— 所有 sqlite 报错退化成
  `***`（跨请求会话的用例因此全红才暴露）。现改为 `redact_msg`：**只有文本里真的出现凭据 URL**
  时才替换凭据段，其余原样保留。

### docs

- `db-guide.md` 新增 **§4.5 跨请求事务**（三步向导、最小配置、装配期 fail-loud、13 行方法表、
  六条硬规则、生命周期、sqlite 1 连接现实）；`api-manual.md` §6 db 指针段与 §11 指针、§13 限制表
  新增 3 行、排障表新增 7 行；`scenarios.md` 新增**场景 49**（三步向导 + 常见坑）；
  `SKILL.md` 陷阱速查新增 6 行；`devkit/README.md` 新增 v0.1.95 段并同步文件职责表；
  `docs/api/06-db.md` 增方法行 + 「跨请求事务」小节；`docs/plugins/plugin-development.md`
  新增 **§15.7**（事务可能跨请求存活：`TxSession: Send` / 不捕获请求级身份 / 收尾可能永不到来 /
  不自行发事务控制语句 / 语句要能被打断）。

### 装配期 fail-loud（拒启）

`enabled: true` 但 `allow` 四维全空（拒绝开放无授权名额）；`max_sessions` / `max_per_owner` 为 0；
`max_per_owner > max_sessions`；`idle_timeout_secs` 为 0；`max_lifetime_secs < idle_timeout_secs`。
sqlite 别名上启用 → 打 `warn:`（池只有 1 条连接，会话会独占该别名）。

### 待做（诚实登记）

- 语句**不可中断**：寿命到达只判死会话、不声称能中止后端正在跑的语句（U-5 execution-id 取消
  仍未实现）；reaper 对正在持锁的会话只跳过（`try_lock`），靠语句侧的硬截止兜底。

### 测试

`src/bridge/db_session.rs` 15 用例（临时文件库跑 `Bridge::run`，一 run = 一请求）+
`src/bridge/handle_core.rs` 5 用例：跨请求可见性（只有 commit 才对外可见）、rollback + tombstone、
请求边界不回收、默认关闭、`allow` 逐 op 重判、`require_identity`、未知/他人/畸形 id **同一文案**
（断言完整 id 不出现在错误里）、容量上限、事务控制与会话状态语句 7 条全拒、与 `db.tx` 双向互斥、
跨别名拒绝、`discard_alias`、空闲过期 + 回滚、`close` 幂等 + `stats`、`touch` 报剩余寿命。

## v0.1.94（未打标签）

> 与 v0.1.95 **同批提交**：两期改动在同一工作树里，且文档文件（api-manual / db-guide /
> scenarios / SKILL）两期的编辑交织不可切分，故未单独切出 v0.1.94 发布点；
> `oj/Cargo.toml` 直接记 0.1.95。版本分界以 0.1.95 那次提交为准。

**dbx Web 对齐 · L6（U-6 插件侧方言解码）**：`oj-db-mysql` / `oj-db-postgres` 补齐读侧受限类型，
并修掉一个**静默错值**与一处**同列两结论**的分叉。设计文档
`docs/plans/2026-10-28-dbx-web-l6-u6-dialect-decode.md`（含四路评审处置表）。**不改 ABI_VERSION**
（纯插件内部 + 文档；`oj-plugin-ffi` 未动），但**两个插件须与本版同批重建**（各自 0.1.2 → 0.1.3）。

### feat(db)

- **U-6 mysql 读侧补齐**（`oj-db-mysql` 0.1.3）：`DECIMAL`/`NEWDECIMAL` → **十进制字符串**
  （不经 f64，保精度）；`DATE`/`TIME`/`DATETIME` → ISO 8601（`TIMESTAMP` 是 UTC 语义 → 带 `Z`）；
  `YEAR` → number；`JSON` → **JSON 文本**（不自动 `JSON.parse`）；`BIT(n)` → **位串**
  （`b'10101'` → `"10101"`）。分派点在既有六条探测链**之后**，不改任何既有列的判定顺序。
  仍未覆盖的（`GEOMETRY` 家族、`SET` 等）继续响亮报错，文案加 `ST_AsText(x)` / `cast(x as char)`
  可执行提示与 `docs/devkit/db-guide.md §10.6` 锚点。
- **U-6 postgres 读侧补齐**（`oj-db-postgres` 0.1.3）：`numeric` → **十进制字符串**；`date`/`time`/
  `timestamp`/`timestamptz` → ISO 8601（后者带 `Z`）；`json`/`jsonb` → JSON 文本；`uuid` → 规范文本；
  **一维数组** → JSON 数组（白名单 19 个元素类型，元素 `NULL` → `null`，用 `Vec<Option<T>>` 解码）；
  `float4` → number（4 字节，`1.1::real` 读回 `1.100000023841858`，不做舍入粉饰）。
  仍未覆盖的（`timetz`、`bit`/`varbit`、范围、几何、复合、多维数组）响亮报错。
- **`oj-db-postgres` 池 typed 化**：`query`/`exec`/`tx_*` 由 `Pool<Any>` 改为 `Pool<Postgres>`，
  `Tx` 改为 `TxInner` 双路枚举（与 `oj-db-mysql` 的 `Pooled` 同构）；`sqlx` 增 `chrono`/
  `bigdecimal`/`uuid` feature。**为什么必须改**：`sqlx::Any` 只实现 `bool/i16/i32/i64/f32/f64/
  String/Vec<u8>` 的解码（`sqlx-core/src/any/types/`），上面这些类型在 Any 上取不出——只修
  `column_json_pg` 会得到「`db.stream` 能读、`db.query` 报错」的**同列两结论**分叉。

### fix(db)

- **MySQL `BIT(n>1)` 静默错值**（自 typed 化起长期存在）：`bool::compatible` 无条件包含
  `ColumnType::Bit`、UNSIGNED 的 `u64::compatible` 也含 `Bit`/`Year`，探测链把 `BIT(5)` 读成
  `true` 或数字。现按**类型名**在探测链之前短路（`YEAR` 同理：`int.rs` 没有 Year 分支）。
  真库用例 `real_mysql_dialect_types_decode_readable` 钉死位串输出。
- **PG `numeric` 标度假精度**：sqlx 的 `TryFrom<&PgNumeric> for BigDecimal` 丢弃服务端 dscale，
  把标度硬算成 4 的倍数（`sqlx-postgres/src/types/bigdecimal.rs`）——`1.5` 会读成 `1.5000`。
  统一 `normalized()` 去尾零（值精确、不动有效位）。MySQL 的 `DECIMAL` 由协议文本解析，标度
  是服务端给的，**原样保留**（`12.30` 仍是 `"12.30"`）——两方言的口径差异已写进文档。
- **错误串标识符消毒**：两个插件的列名进错误文案前过滤控制字符并截断到 64 字符
  （日志注入面），补离线用例钉住（含多字节列名不得误加省略号）。

### docs

- `db-guide.md` §10.6 重写「读侧值契约」与「三方言读侧边界」两表（新增 12 行类型 + 「只读」
  红线 + PG 去尾零成因）；`api-manual.md` §6 db 读侧边界段与 §13 限制表同步；`SKILL.md`
  陷阱速查换 3 行（GEOMETRY 仍报错 / PG 去尾零 / `42804` 写回须 `::type`）；`scenarios.md`
  新增**场景 48**（读写范式 + `JSON.parse` + `select *` 陷阱）；`plugin-development.md` §15.6
  验收清单新增「扩展类型三路径逐值一致」与「`sqlx::Any` 解不出就池 typed 化」两条；
  `numeric-limits.md` §4 第 10 项扩写 + 新增第 11 项（PG 边界）。

### 测试与挂账

- mysql：`real_mysql_dialect_types_decode_readable`（宽表 `query` + `stream` 双路径）、
  `real_mysql_unsupported_column_types_error_loudly`（收窄到 GEOMETRY，钉 `ST_AsText` 提示）、
  `given_hostile_column_name_when_safe_ident_then_control_chars_stripped`。本机已用
  macOS `container` 起 `mysql:8.4` 实跑 **17/17 全绿**。
- pg：`real_pg_dialect_types_decode_readable`（`query` + `stream` + `tx_query` 三路径逐值一致）、
  `real_postgres_unsupported_column_types_error_loudly`（改钉 `point`）、
  `given_padded_scale_when_decimal_text_then_trailing_zeros_stripped`、
  `given_hostile_column_name_when_safe_ident_...`。本机 `postgres:16-alpine` 实跑 **19/19 全绿**。
- **CI 挂账**：上述真库用例 env-gated（`OJ_TEST_MYSQL` / `OJ_TEST_PG`），CI 无 service →
  未设环境变量时**静默 skip（skip-as-pass）**，故 CI 绿不代表这两种方言的行形状被覆盖。

## v0.1.93

**dbx Web 对齐 · L5（P0 主旅程）**：U-8（sqlite 错误信封化）、U-6（读侧解码扩展）、U-1（动态授权运行期生效 + 热更分类）、U-3（跨 isolate 失效广播）。设计文档 `docs/plans/2026-10-28-dbx-web-l5-p0-main-journey.md`（含四路评审 16 项处置）。**不改 ABI_VERSION**（纯 host 侧 + JS 全局）。

### feat(db)

- **U-8 sqlite 错误信封化**：`accessor_sqlx.rs` 8 处纯文本错误 + `stream_query` 内联 `e.to_string()` 全部走 `sqlite_err(e, ctx)`，按 sqlx 变体映射到既有 `DbErrorCategory` 八值（`Syntax`/`Constraint`/`Timeout`/`Connection`/`Capacity`/`Unsupported`/`Cancelled`/`Internal`），携带 `retryable`/`sessionDisposition`；message 经 `secret::redact` 脱敏，**绝不回显 DSN/凭据**。sqlite 专用纯文本回退删除。
- **U-6 读侧解码扩展**：`column_json` 原 `unwrap_or(Null)` 静默丢值改为**显式报错**（含列类型名）；未知/不支持类型不再静默回退。sqlite 路径规范化（仅吃 sqlite 行，Any 驱动经类型名反射归一，不引入未实现 `Decode<Any>` 的强类型）。
- **U-1 动态授权运行期生效**：新增 `db.access.grant(alias, allow, opts?)` / `db.access.revoke(alias)`——
  把「放行维」(角色/主体四维并集) 注入运行表，无需重启即对被授权主体放行（默认 read-only）；
  `revoke` 仅回落 config（非删 config）、拒绝撤销 config 兜底项（显式报错）。与 `db.client` 同特权门
  （`db_client.allow` 四维并集、fail-closed），安全敏感度更高 → 必发 `DB_ACCESS_AUDIT`。
  合并语义：运行时项只动 `allow`，不放开 config 的 `read_only`/`max_rows`/DDL/危险写（防提权）；
  未声明动态别名仍 fail-closed。
- **U-1 热更分类**：`db_access` / `db_client` 纳入 config diff 已知键并标 `restart_pending`（改这两段须重启），消除旧授权静默盲区（旧版误标 `applied`）。

### feat(db_client)

- **U-3 跨 isolate 失效（epoch）**：`ClientDbRegistry` 增逐别名世代号 `epoch`，register/re_register/remove 各 +1；
  新增 `db.epoch(name)`（host 权威）与 `op_db_epoch`。`DB(name)` 缓存**每次调用**校验 epoch（修复 cache-hit 短路），
  delete/reRegister 后 JS 侧及时失效。正确性不依赖 JS 持有的 epoch（查询 op 按名从 host registry 重解析 accessor），
  恶意 handler 覆写缓存 epoch 也无法复用已删连接。

### fix(db)

- `known_top_level_keys` 补 `db_access` / `db_client`（消 `unconsumed config sections` 噪声 + 使其进入 diff 分类）。
- **`enforce: deny` 语义校正（v0.1.91 回归修复）**：L3 在 `granted_only` / `check_access_intent` 里加的
  Deny 短路会**忽略 `allow` 硬拦所有人**——`db_access: {defaults: {enforce: deny, allow: {roles: [admin]}}}`
  连 admin 都拿 `db_not_granted`，等于白名单完全失效。现恢复 L1 语义：`deny` = **拒绝违规**
  （命中 `allow` 放行；未写 `allow` 时主体全放行、`read_only`/DDL/危险写/`unknown` 策略位照常执行）。
  L3 的「动态库默认拒所有人」改用「声明且为空」的 `allow` 表达（空表 `allow` 本义是「不限制」，
  无法表达拒绝）。顺带修复 `db_policy::behavior` 6 个长期红的用例（`role_grant_hit_and_miss` /
  `as_tenant_voids_the_tenant_dimension` / `task_bridge_reports_source_task` /
  `introspect_granted_only_blocks_unauthorized` / `deny_read_only_blocks_write` /
  `as_system_does_not_exempt_access_control`）。
- **`db.access.grant` 改为真授权**：运行期项 `enforce` 由 `warn`（只记日志不拒）改为 `deny`——
  否则「授权」对未授权主体毫无约束力。静态别名上 grant 时若 config 未限制主体则**成为白名单**
  并把 `off` 抬到 `deny`（`off` 档没有授权判定，grant 会是空操作）；config 已有白名单则按
  **逐维并集**追加（原先整体替换会挤掉 config 已授权的角色）。
- **`db.allowed()` 与运行期授权同源**：改用含 grant 表的归一策略，并让运行期授权的动态别名进入
  连接树（此前只看 config，运行期授权的库在 `db.allowed()` 里仍是「假入口」）。

## v0.1.92

**动态数据源登记的实例化能力（L4，client 轴）**：把 L3 的 `db.client.register` / `reRegister` / `delete` /
`list` / `has` / `test` 正式确立为 **DB 实例的实例化 / 生命周期 API**——`register(name, dsn)` 即
`db = new DB(name, dsn)` 构造实例、`delete` 销毁 + 驱逐缓存、`reRegister` 替换底层连接。

**范围收窄（实施前用户拍板）**：四路评审初拟的「`default` 库 `oj_client_db_registry` 表写穿 + 回放」方案
**不落地**——框架**只提供实例化能力，落盘持久化由应用侧负责**。故本版**不**引入 `db_client.persistence`
配置、`ClientDbStore`、`client_store` 等任何框架级落盘代码。设计文档 `docs/plans/2026-10-28-db-client-axis-l4.md`
记录评审与最终拍板。

**耐久登记的应用侧配方**：应用在自己表里存 `(name, ENC[...] 密文 dsn)`（`secret.seal` 密封，绝不存明文），
启动初始化 handler 里逐条 `db.client.register` 重建（单条不可达 → 跳过 + warn，不 brick 启动）。存储介质 /
加密 / 备份全是应用关切；多实例各自回放、都指向同一真实 DB 即一致（DB 实例本就是 per-process 连接池）。

### feat(db_client)

- 明确 `db.client.register` 为实例化原语（L4 建模视角）：构造 DB 实例实体、`DB(name)` 立即可用。
- 文档契约：api-manual §6 `db.client` 标注「框架不落盘，耐久由应用负责」+ §13 限制表、scenarios 场景 42
  新增应用侧持久化配方、SKILL 陷阱速查、`docs/db-guide.md` §11.6 扩写、README 版本同步段。

### fix(db_client)

- 无框架级代码改动（L4 为范围收窄 + 文档）；既有 L3 实例化 / 生命周期 / 访问控制 / 脱敏红线全部保留。

## v0.1.91

**动态数据源登记（L3，client 轴）**：运行期把任意 DSN（复用装配期同集的 `DbBackendRegistry`——
内置 sqlite/memory，mysql/postgres 经插件）登记为命名数据源。登记后别名直接进入 `DB(name)` 解析路径，
复用 L1 访问控制（v0.1.89）+ L2 结构内省（v0.1.90）+ 全部 query/exec/stream，**不另起平行 API**。

新增配置段 `db_client:`（`enabled` 默认 false，fail-closed）；装配期 fail-loud：
`enabled=true` 且 `allow` 四维全缺（无限制）直接拒启动（防「开了忘配」全开，SSRF / 内网横向移动面）。
新增六 op：`op_db_client_register` / `test` / `delete` / `re_register` / `list` / `has`，经
`db.client.{register,test,delete,reRegister,list,has}` 暴露。

安全红线（四路评审 [安全·阻断] 裁决）：
- 未声明 `db_access.<name>` 的动态库**默认 deny**（fail-closed）——`policy_for` 对未声明动态别名清空
  `allow` + `enforce=Deny`，杜绝「登记即全员可查内网库」。
- 登记门 `asSystem()` **不豁免**（`identity` 不读 `ReqState.system`）。
- 连接错误与 `list` 输出均经 `secret::redact` 脱敏，绝不回显 `user:pass@`。
- 审计日志 `DB_CLIENT_AUDIT`（register/delete/reRegister）。

设计文档见 `docs/plans/2026-10-27-db-access-control-core.md` §「动态连接登记（client 轴）」与
`docs/plans/2026-10-28-db-client-axis-l3.md` §10（四路评审裁决）。

### feat(db_client)

- 运行期动态数据源登记（client 轴）：register / test / delete / re_register / list / has 六 op。
- `db_client:` 配置段：`enabled` / `max_entries` / `allow`（四维并集，缺省 fail-loud）。
- 未声明 `db_access.<name>` 的动态库默认 deny（fail-closed）。
- `config_dir` 注入 `DbBackendRegistry::connect` 的 sqlite 相对路径归一基准。

### fix(db_client)

- 登记门 `enabled=false` 结构化拒绝（`reason: db_client_disabled`）；非授权 caller 拒绝
  （`reason: db_client_not_authorized`）。
- 连接失败错误与 `db.client.list` 的 `dsn` 字段均脱敏。

## v0.1.90（未打标签）

**db 结构内省（L2）**：把 `db.listTables` 的「表名级」扩到列 / 索引 / 外键三级，对齐 dbx 的连接树
展开。宿主侧实现，**不动 FFI**（`ABI_VERSION` 仍为 12，无插件 bump）。SQL 由宿主生成、表名只经绑定
参数。设计文档见 `docs/plans/2026-10-28-db-introspection-l2.md`（含四路评审记录与待做登记 T8–T11）。

### feat(db_introspect)

- 新增 `src/bridge/introspect.rs`：三方言 SQL 引擎常量 + 方言选择 + 结果上限（`MAX_ROWS = 1000`）。
  投影列别名三方言统一，由 `columns` / `indexes` / `foreign_keys` 三个聚合函数消费成 JS 契约形态。
  只放 SQL 常量与方言知识（不含执行），运行期 op 与 CLI（`oj schema`）共用同一份方言知识，
  避免 CL/运维两套各自漂移（T5：`'public'` → `current_schema()` 已同步 `oj/src/schema.rs`）。
- 新增三个 op：`op_db_list_columns` / `op_db_list_indexes` / `op_db_list_foreign_keys`
  （+ JS `db.listColumns` / `listIndexes` / `listForeignKeys`，`db.tx` 回调同签名）。
- 三方言**同构返回**：`nativeType` 是方言**原始声明文本**（sqlite `type` / mysql `column_type` /
  pg `format_type`，零归一化）；`origin` 统一为 `c`(普通) / `u`(唯一) / `pk`(主键)——sqlite 的
  `create unique index` 在 `pragma_index_list.origin` 里归 `c`，已按 unique/origin 派生统一口径；
  复合外键 `columns[i]` ↔ `refColumns[i]` 按位配对；sqlite 外键 `name` 恒 `null`。
- 表名一律**绑定参数**（零标识符内联）；`%` / `_` 在表名里是字面量等值匹配，**不是 LIKE**
  通配符。表不存在 / 不可见 / 在别的 schema → 一律**空数组**（不报错不区分），先校验表名用
  `db.listTables(prefix)`。
- 表名入参校验：长度 > 128、含 NUL / 控制字符、或（sqlite）含 `.`（挡 `other.secrets` 跨库内省）→
  空数组（不把畸形输入变 500）。
- 每 op 硬上限 1000 行（元数据规模天然小）。
- 与 `db.listTables` 一并过 `db_access` 的**授权维**（`granted_only`，新增于 v0.1.89 设计）：
  未授权主体连表结构都枚举不到；`db.asSystem()` **不豁免**、`warn` 档放行并落 `DB_ACCESS_DENY`、
  内省恒只读不受 `read_only` 限制（只读库也必须能看结构）。别名用 `guard::bound_db` 后的物理名。
- 未知方言 → 结构化 `OJ_DB_UNSUPPORTED`（`e.data.capability` 点名 `list_columns` /
  `list_indexes` / `list_foreign_keys`），**绝不回落 sqlite**。
- 顺带修 `op_db_list_tables` 的 PG 分支漏 `::text`（`information_schema.tables.table_name` 是
  `name` 域，sqlx Any 驱动解不了该 OID，且「空库不触发、建表后才崩」）——与 `introspect.rs` 同口径。

### 行为变更

- 会话级语句 `USE` / `SET search_path` / `set_config('search_path', …)` / `ATTACH` / `DETACH`
  由只读 / 未知 **改判为写**：池化连接上这些是会话级改写，会污染后续请求并改写内省可见范围；
  `deny` + `read_only` 站点即被挡（属既有敞口的补强，原按只读放行）。
- `db.listTables` 与三个新 op 现在受 `db_access` 授权维约束（`deny` 档未授权主体无法枚举表结构）。

### 边界（文档已明示，不是安全边界）

- 内省是**目录读**，**不是**标识符白名单：禁止把列名回填 `db.table()` 构造器或拼进裸 SQL
  （构造器只认 `SchemaRegistry`）；`information_schema` 只返回当前连接账号可见的对象，不等于
  「库的完整结构」。
- 内省只覆盖当前库 / 当前 schema（PG `current_schema()` / mysql `DATABASE()` / sqlite 单文件），
  不跨 schema；视图 / 触发器 / 数据类型字典 / CHECK 不在内省范围（待做）。
- `nativeType` 不做跨方言归一化（归一化 = 半套 DDL 还原，越界）。

### docs

- `docs/db-guide.md` 新增 §11.5.7「结构内省」+ 三方言差异对照表 + 红线。
- devkit 四件同步：`api-manual.md`（§6 三方法行 + 类型表 + `OJ_DB_UNSUPPORTED` 闭集增三项 +
  §13 限制表 3 行 + 陷阱 5 条）、`scenarios.md` 场景 47、`SKILL.md` 陷阱 5 条、
  `README.md` v0.1.90 段落；`sample/global.d.ts` 增三 interface 与三方法。
  `cargo xtask build` 归置 `bin/devkit/`（`cargo test --release -p xtask` 校验一致）。

### 待做登记（不在本版）

- T8：是否补 `db.describeTable()` 聚合 op（等产品有前端反馈）。
- T9：内省范围装配期冻结（db/schema 从 DSN 解析，需评估多 schema 部署）。
- T10：CLI `oj/src/schema.rs` 完整迁移到 `introspect.rs`（本期只做了 `'public'` → `current_schema()`）。
- T11：视图 / 数据类型字典 / 触发器 / CHECK（`db.listViews` 等）。

## v0.1.89

**db 访问控制核心（L1）**：对齐 dbx 多库能力的第一步——顶层 `db_access:` 段提供库级授权、
语句风险分类、危险写门、只读位、行数限额与决策可观测。宿主侧实现，**不动 FFI**（`ABI_VERSION`
仍为 12，无插件 bump）。默认 `enforce: off` → **不配 `db_access:` 与升级前行为完全一致**。
设计文档见 `docs/plans/2026-10-27-db-access-control-core.md`（含四路评审记录与待做登记）。

### feat(db_access)

- 新增 `src/bridge/db_policy.rs`：库级策略表 + 语句风险分类（`readonly`/`write`/`ddl`/`tx`/
  `unknown`）+ 授权判定 + 限额 + SQL 脱敏。
- 顶层 `db_access:` 段（`defaults` + 逐库覆盖条目）：`enforce`（off|warn|deny）、`read_only`、
  `allow_ddl`、`allow_dangerous`、`max_rows`、`allow.{modules,roles,tenants,sources}`。
  逐库条目**逐键继承** `defaults`（`allow` 逐维覆盖）——避免「全局设防被一次局部微调静默解除」。
- 授权四维**并集**：任一已声明维度命中即放行；未声明维度不参与限制。声明为空数组 = 无人可过。
  fail-closed：取不到身份的维度一律不命中。
- 危险写门：UPDATE/DELETE 无 WHERE / 多表 / 恒真谓词 → `db_dangerous_write`（主判据是有无
  WHERE，恒真集只用于收紧）。
- 挂载点：`op_db_query` / `op_db_exec` / `op_db_stream_open`（词法分类）与 `op_db_query_build`
  （构造器走精确意图，不经词法）。`enforce: off` 零开销早退。
- 限额：`max_rows` 对 raw `db.query` 是**取回后截断**（响应打 `X-OJ-Row-Limit`），对 `db.stream`
  是**提前终止**（真省后端拉取），构造器路径取 `min(声明 limit, max_rows)`。范围 `[1, 100000]`。
- 自省：新增 `op_db_allowed` / JS `db.allowed()`——只列**当前主体有权限**的库别名与能力位
  （数据面板的库选择器以此为准；硬编码 `db:` 段别名会列出「点了才报错」的假入口）。
- 观测：`SqlEvent` 增 `risk` / `operator`（`user.id`）；拒绝与告警落前缀 `DB_ACCESS_DENY` 的
  结构化日志，按 `(alias, reason)` 聚合计数（warn 档逐条落会被刷爆）。
- 装配期 fail-loud：未知键点名、`max_rows` 越界、`read_only` + `allow_ddl` 矛盾、非法档位
  一律启动报错（不静默取其一）。
- 分类自带**独立**词法器（保留 MySQL 可执行注释 `/*! */` 内容），`guard.rs` 一行未改——
  复用 `strip_literals` 会让 `DELETE FROM t WHERE 1=1 /*! tenant_id */` 借注释伪造租户命中。

### 行为变更（默认档下不生效）

- `db.asSystem()` **不豁免** db 访问控制（它只保留租户守卫豁免的既有语义）。升级到 `deny` 档
  前须检查存量 `asSystem` handler。
- `db.asTenant()` 自填的租户在 `tenants` 维**不作数**——该维只认服务端注入的租户（否则匿名
  handler 可自授租户借道跨租户）。

### 边界（文档已明示，不是安全边界）

- `read_only` 是**宿主侧文本级判定**，真写防线仍是 DB 账号 GRANT。
- `max_rows` 对 raw 是**取回后截断**（响应整形，非限流 / DoS 防线）。
- 本策略**只约束 JS 提交的 SQL**：平台自生成 SQL（`db.nextSeq` 序列表 DDL、`db.listTables`
  内省）与 CLI 通道（`oj migrate` / `oj schema` / `oj build`，不经 bridge）不适用。
- 分类是 best-effort 词法，不是解析器：复杂语句落 `unknown` 并按最严档拒（fail-closed）。
- `sources` 只有 `http` / `task` 两个取值（WS 帧按 `http` 计）。
- `sql_guard=deny` 下「raw SELECT 未登记表」的敞口**原样保留**，不得读成已修复。

### docs

- `docs/db-guide.md` 新增 §11.5「db 访问控制」（配置 / 授权 / 分类 / 限额 / 自省 +
  **承诺 / 不承诺**两栏表 + 升级须知）+ 报错速查 5 行。
- devkit 四件同步：`api-manual.md`（§6 `db.allowed()`、§10 `db_access` 段、§13 限制表 7 行 +
  陷阱 4 条）、`scenarios.md` 场景 46、`SKILL.md` 陷阱 7 条、`README.md` v0.1.89 段落；
  `sample/global.d.ts` 增 `DbAllowedEntry` 与 `DBInstance.allowed()`。`cargo xtask build` 归置
  `bin/devkit/`（`cargo test --release -p xtask` 的 devkit 契约用例校验产物与源一致）。

### 待做登记（不在本版）

- T1 `guard.rs` 的 `first_kw` 同样被 `WITH ... DELETE FROM` 打穿（既有租户守卫语义变更，需单独评审）。
- T2 档位类型归一（`ownership_deny` / `SqlGuard` / `Enforce` 三套并存）。
- T3 sqlparser 引入（触发条件：需要判定「谓词是否覆盖到正确列」时）。

## v0.1.88

数据库方言能力模型（M1）：ABI 12（describe 工厂级能力槽 + 结构化错误信封）、两层方言模型
（枚举保留为 known 子集 + 边界描述符 + 六门控点 + 删除 Sqlite 回落）、default-throw cancel、
mysql/pg/sqlite 迁移、占位符触发条件切换（逐字节等价）、sql_trace 扩展、清单锁装配 + 启动能力位一览。

### feat(db)

- ABI 12：DataAccessorVtable 增工厂级 `describe()` 槽，返回 `{dialect, capabilities}` JSON；
  `ABI_VERSION` 11 → 12（严格相等门禁），宿主 + 插件同产物重编发布。
  `oj-plugin-ffi` 0.1.2 → 0.1.3、`oj-db-mysql` 0.1.1 → 0.1.2、`oj-db-postgres` 0.1.0 → 0.1.2。
- 方言契约从闭集枚举演进为「开放方言名 + 能力位」：新增方言接入零宿主逻辑分支。
- 结构化错误信封（category/retryable/session_disposition/message/data）跨 FFI，宿主单点
  `parse_raw`；未知方言六门控点统一返回 `OJ_DB_UNSUPPORTED`（builder/exec_route/list_tables/
  next_seq/search.*/migrate/seed），无 Sqlite 回落。
- **裸 SQL 路径对开放方言全量可用**：`db.query` / `db.exec` / `db.stream` / `db.tx` 不再受方言
  门控（门控只覆盖宿主替你生成 SQL 的六处）。新方言接入的可用面因此非零。
- JS 错误面：既有方言错误消息文本逐字节冻结；新错误条件以稳定 `code`/`data` 暴露
  （`OJ_DB_UNSUPPORTED` + `data.capability` + `data.dialect`）。
  **冻结范围界定（唯一例外，设计 §5.1）**：db 轴宿主侧的 `ffi <op>: ` 前缀被移除——ABI 11 及
  以前该前缀与插件自身文案叠加成 `ffi db query: db query: <sqlx 原文>` 双前缀，现为
  `db query: <sqlx 原文>`（message 主体逐字不变）。若 handler 曾匹配 `^ffi db ` 请改为匹配
  主体前缀；快照测试 `db_error_text_snapshot_is_frozen` 钉死该文本。
- JS 错误面（外显补齐）：除 `e.code` / `e.data` 外，db 错误现另带 `e.retryable`（布尔）与
  `e.sessionDisposition`（`keep`/`reset`/`close`）——重试决策不必解析 `data`。`db.tx` 内、
  构造器路径、`db.stream` 的错误同样携带（此前 builder / tx / stream 的异步入口会退化成
  纯文案，属实现缺口，现统一）。
- 插件与诊断面：`plugins()` / `ojInfo()` / `GET {base}/plugins` 增 `caps` 列
  （`{dialect, capabilities[]}`，与插件 `describe()` 同词汇；非 db 轴插件为 `null`）；
  `oj info` 文本输出补 db 插件的能力行（与启动横幅同口径）。
- 插件清单锁：`cargo xtask build` 末尾写 `bin/plugins/<triple>/plugins.lock.json`
  （`[{name, abi, fingerprint}]`）；扫描装配时锁外库文件**拒载并点名**（增量覆盖残留旧插件的
  典型症状），锁内条目缺失或 abi/fingerprint 与实物不符则 stderr 告警（整体拷贝不完整的信号）。

（逐任务明细见各 commit；本段为 M1 总览，任务级 fix/feat 随提交补充。）

### fix(db) — postgres 流式整数类型

- **`db.stream`（typed 流式）在 postgres 上读 `int4`/`int2`（`integer`/`smallint`）列会硬报错**
  「column 'x' has type 'INT4' which this plugin does not decode yet」。根因：sqlx 的
  `Type<Postgres>` 是**严格等值**匹配（`i64::compatible` 只认 `INT8`），而 `column_json_pg`
  只试了 `i64`；Any 回退路径的 `i64::compatible` 是 `is_integer()`（全整数宽度），所以
  `db.query` 一直正常，只有流式受影响。现补 `i16`/`i32` 两个分支，与查询路径逐值对齐。
  真库回归用例 `real_pg_stream_decodes_common_numeric_types`（同时钉死 `real`/FLOAT4 在**两条**
  路径上都保持「不支持 + cast 指引」，避免只补一头造成分叉）。`oj-db-postgres` 0.1.1 → 0.1.2
  （ABI 不变，可原地替换）。仍未解码的类型（`real`/`jsonb`/`numeric`/`uuid`/时间戳/数组等）
  继续响亮报错并给出 `cast` 指引。

### docs(db) / tools — 方言接入资料与 db 轴模板（阶段三的无库切片）

`oj-db-oracle` / `oj-db-dameng`（阶段二）仍卡在达梦 DPI 再分发许可与 Go triple 矩阵两道外部门禁上，
故先落地**不需要真库与外部许可**的那部分：类型映射表、conformance 清单、可拷贝的 db 轴骨架。

- `docs/db-guide.md` 新增 **§10.6 类型映射表与值契约（跨方言）**：六类 schema 类型 ×
  sqlite/mysql/pg/oracle/DM8 的 DDL 映射（后两列标注「M2 方案级 / 待真库复核」，不作生产依据）、
  读侧 JSON/JS 值契约、三内置方言读侧边界表（点名 **sqlite 仍会静默 `null`** 属历史包袱、新插件勿照抄），
  以及新方言四条硬要求——其中「禁止 `Unknown` 静默当 text」在写下时确有其事（核心侧
  `from_schema_type` 兜底把 `type: varchar` 归 `Unknown` 按文本处理，租户守卫因此在 PG 上退化成
  `operator does not exist: bigint = text`）；该缺口已由下节 `fix(schema)` 闭合，本段留作背景。
- `docs/plugins/plugin-development.md` 新增 **§15 新增数据库方言 conformance 清单**：五步接入、
  8 能力位注册表（逐能力位写明宿主消费点 + 正例 + 反例）、错误映射骨架（含 dbx 侧二手证据的达梦
  错误码 `-5669` / `-6118` / `-3325` / `-2207`，明确标注待 M2 真库复核且**不得照搬 Oracle 编号**）、
  sidecar 五条生命周期契约、发布形态与排障入口，以及 14 条可直接拷进 PR 的验收清单。
- 新增 `tools/plugin-template-db`：**db 轴 cdylib 插件骨架**（`demo` 方言，进程内，不连真库）。
  `describe()` 能力位自报 / 结构化错误信封（8 类 × 5 字段，用枚举而非字符串防 typo）/
  流式三态信封（`rows`·`done`·`error`，绝不裸 `null`）/ 句柄·事务·游标生命周期全部摆全，
  11 个自检用例逐条对应 §15.6。能力位与行为由**同一组常量**驱动：翻转 `SUPPORTS_STREAM` /
  `SUPPORTS_CANCEL` 后套件仍全绿（声明与实现不会漂移）。真实驱动只需替换 12 个 `do_*`。
  不进 workspace members（与既有泛型轴模板 `tools/plugin-template` 同款：拷贝使用的骨架）。
- 交叉引用：§10.5 能力矩阵、§10.6、§15 与模板 README 四向互指，运维侧仍以 `api-manual.md`
  「结构化数据库错误」为准。

### fix(schema) — 列类型不再静默降级成 text

- **复核结论（先纠正一处自己的文档判断）**：`schema.yaml` 这条路上未知类型**本来就被拒**——
  `SchemaFile::parse` 在声明期点名原串 + 列出支持清单（`type: varchar` 会得到
  `schema: 表 "t".tenant_id: 未知列类型 "varchar"（支持 integer/bigint/text/boolean/double/blob；
  其余类型请写 migrations/NNNN__desc.sql）`）。真正的静默降级只存在于核心侧：`ColumnType::
  from_schema_type` 的兜底分支把不认识的串归 `Unknown`，而 `Unknown` 的语义是「按 text 处理」。
- 收紧为**不可能静默**：`ColumnType::from_schema_type` 返回 `Option<Self>`（不再兜底），并新增
  `ColumnType::SCHEMA_TYPES` 作为六类词汇表的唯一来源（解析、错误文案、校验共用，杜绝两处清单
  漂移）；`SchemaFile::registry_tables()` 返回 `Result`，未识别类型**拒载并点名 表.列**——
  即使有人绕过 `parse()` 直接反序列化，也走不到「当 text」。
- 顺带删掉 `oj/src/schema.rs` 里与核心重复的 `ColType` 枚举（同一份词汇表原本有两处定义），
  DDL 生成与 `validate_tenant` 改为直接判 `ColumnType`。
- 影响面：`schema.yaml` 正常路径**文案与行为逐字不变**（错误串仍由同一份词汇表拼出）；只有
  「绕过 parse 的路径」从静默降级变为拒载。`Unknown` 语义收窄为「列类型未声明」（旧装配路径
  `table()` / 既有夹具），仍按 v0.1.23 行为处理——这条向后兼容契约有专测钉死
  （`unknown_column_type_tenant_still_binds_text`：取「纯数字租户头」做判别，`Unknown` 一旦
  被误当数值，绑定参数会从 `"7"` 变 `7`，断言立刻红）。
- 测试：`from_schema_type_maps_exactly_the_six_declared_names`（六项全命中且不落 `Unknown`）、
  `from_schema_type_never_silently_falls_back`（11 个应拒串：`varchar`/`VARCHAR(64)`/`jsonb`/
  `INTEGER`/`int`/空白变体等一律 `None`）、`registry_tables_rejects_unknown_type_even_when_parse_is_bypassed`
  （刻意用 `serde_yaml` 绕过 parse 的对抗用例）、`unknown_column_type_tenant_still_binds_text`
  （旧路径 `Unknown` 仍绑字符串，锁死兼容面）+ 真机 `oj serve` 双向验证（`varchar` 拒启并点名、
  改 `text` 后正常建表启动）。

### docs(db) / ops — `db.dialect()` 迁移范式 + 运维插件面（M3 收尾切片）

M3 的 5 个任务域至此全部落地（前 3 个见上一节的方言资料/模板；本节补余下 2 个）。
两域原本挂在「等 M2 真库」上，复核后确认**结构性内容不依赖真库**：迁移范式的方向恰恰是
「不要按方言名分派」，而运维手册里的报错文案可以**逐字取自当前已实现的代码**。

- `docs/db-guide.md` 新增 **§10.7 `db.dialect()` 的红字与迁移范式**：方言名是开放集（插件
  `describe()` 声明什么就是什么），`if (d === "mysql") A else B` 会在新方言接入后把 B **静默**
  发给它（占位符风格错、`ON DUPLICATE KEY` 发给 Oracle），报错却落在引擎侧。给出三档迁移
  （① 删掉：占位符 / 取 id / 列目录 / 取号都由宿主或平台 API 吸收；② 换问法：能力问题直接调用
  并接 `OJ_DB_UNSUPPORTED`；③ 保留：真方言特有 SQL 用**白名单对象键 + 未知方言 `throw`**），
  附反面样例与「别把 `dialect()` 缓存成模块常量」「别在 handler 里按 `caps` 分派」两条边界。
- `docs/devkit/api-manual.md`：`db.dialect()` 行与「方言边界」块补同一条红线；**scenarios 新增
  场景 45**（删分支对照表 + 可照抄的 `_shared/dialect.ts` + 验证步骤 + 五个常见坑）；
  `SKILL.md` 陷阱速查 +1 行（同口径）；`devkit/README.md` v0.1.88 段落纳入场景 45。
- `docs/ops-manual.md`：**§1.2 插件目录与清单锁**（发布物形态、三条纪律、锁与实物不一致的
  四种情形逐字表）、**§6.1 装配期日志**（7 行逐字日志 + 级别 + 含义，`host ABI_VERSION` /
  `plugin … | caps:` 为权威现场）、**§7 排障表 +8 行**（ABI mismatch、锁外文件、identity
  mismatch、符号缺失、能力串 typo、fingerprint 告警、运行期 `OJ_DB_UNSUPPORTED` 的两种成因、
  插件没装上）、**§8.1 回滚三元组**（`bin/oj` + `bin/plugins/<triple>/` + `dist/` 为什么不能
  单换、五步回滚命令、回滚后三项核对、迁移不回滚）。
- 文案一致性口径：`plugin ABI mismatch` / `plugin file not in plugins.lock.json` /
  `plugin identity mismatch` / `plugin symbol missing` / `plugin db capability error` 及两条
  `[oj-plugin]` 告警，全部逐字对齐 `src/bridge/plugin_loader.rs` 的 `Display` 实现；
  横幅格式对齐 `oj/src/serve_cmd.rs::plugin_banner_line`。**M2 落地后需回填**的只剩
  Oracle/DM 厂商错误码分布与 §10.6 两列（已在计划文档「M2 回填点」登记）。
- `cargo xtask build` 归置 `bin/devkit/`；`cargo test --release -p xtask` 的 devkit 契约用例校验
  产物与源一致。

## v0.1.87

WS 目录镜像路由与 `api.ts` 同口径（`--module-root` 下剥布局段）+ 挂载清单外显。

- **fix(ws)**：`--module-root` 布局下 `ws.ts` 的目录镜像路径曾按「文件父目录相对**挂载根**」
  计算，比 `api.ts`（走模块索引的 `{prefix}/{模块根内路径}`）多出一层布局段——
  `src/wiki/api/ws.ts` 挂成 `GET /api/wiki/api/ws`，而文档契约是 `/api/wiki/ws`
  （`api` 是模块根即布局分隔符，不是路由段）。前端按文档连即恒 404。现两侧共用
  `routes::mirror_rel`，平铺布局（无 `--module-root`）路径逐字不变。
- **fix(ws)**：上一条连带的守卫面错位——`path_no_base` 曾为 `/wiki/api/ws`，
  `auth.anonymous_paths` 里按文档写的 `/wiki/ws` 命中不了，浏览器 WS 握手 401
  （浏览器 `WebSocket` 发不了 `Authorization` 头）。现同源推导为 `/wiki/ws`。
- **新增（外显）**：启动打印 WS 挂载清单 `ws: N mount(s)` + 每条 `GET <路径> → <源文件>`，
  命中 `anonymous_paths` 的标 `[anonymous]`。WS 不进路由表也不进 `openapi.json`，
  该清单是唯一权威面——下游工具据此核对，勿从目录结构自行推算。
- **fix(ws)**：两个**不同目录**的 `ws.ts` 映射到同一 URL → 拒启（`ws mount conflict: …`，
  点名两侧文件）。口径统一后该碰撞成为可能，而胜者决定执行哪份 JS
  （会话状态与 `bus.subscribe` 出口都在其中），不能交给文件遍历顺序。
  同目录 `ws.ts`/`ws.js` 兄弟仍是先到先得（release 下 `ws.js` 优先）。
- **fix(ws/api)**：扫描剪枝与模块发现同口径——跳过点目录、`node_modules` 与目录符号链接
  （挂载根下的 `node_modules/**/ws.ts` 不该变成对外端点）。
- **fix(路由)**：根前缀挂载（`prefix: /`）拼出 `{base}//ws`、`//tree` 双斜杠路径
  （注册成功却永远匹配不到）。新增 `routes::join_url` 供 api.ts 与 ws.ts 共用。
- **行为变更（升级注意）**：仅 `--module-root` 且 `ws.ts` 在模块根内时 URL 改变
  （`/api/wiki/api/ws` → `/api/wiki/ws`，旧 URL 变 404），`anonymous_paths` 的守卫面
  同步改变（原 `/wiki/api/ws` 条目失效；表内 `/wiki/*` 之类条目可能让该 WS **变为
  匿名可达**——启动清单会标 `[anonymous]`，请核对）。平铺布局与 release 均不受影响。
- **已知限制（维持）**：release 的 WS URL 仍含模块版本段（`…/news-0.1.0/ws`，dev 是
  `…/news/ws`，两者不同源）；WS 不做 `_name_` → `{param}` 转换；新增/删除 `ws.ts` 需
  重启（dev 无文件监听）。dev/release 分叉的收敛（`oj build` 落 ws 行进 `routes.js`）
  单开工单，不在本版。

## v0.1.86

修 `--module-root` 下 `oj openapi` dev 内省锚点错误（裸包解析被截断）。

- **fix(openapi)**：`oj openapi --module-root` 的 loader `project_root` 曾锚 `dir`
  （源码树根 `src/`），裸包 `node_modules` 行走被截断在 `src`（工程根
  `node_modules` 在其外）——模板预生成 `web/__client/api.ts`（import
  `@oj-module/runtime/...`）内省即 fail-fast，`oj openapi → ojm api` 契约链在
  module-root 工程不可用。现改锚 `config_dir`，与 serve 装配（`app.rs` dev
  分支）同语义；dev / serve 两态 openapi 重新同源。
- **fix(openapi)**：regen 提示在 module-root 模式下原给 `-d`（与 `--module-root`
  互斥，原样复跑即 clap 报错或静默退回平铺语义），改给 `--module-root <dir>`。
- **fix(test)**：Windows 上两例 `module_root_of` symlink 用例期望值未剥
  verbatim 前缀（`\\?\C:\...` → 归一形态，契约由
  `module_root_of_tolerates_verbatim_prefix_mismatch` 钉死）。

## v0.1.85

模块根可配置：`--module-root` 递归发现 + `manifest.yaml` 新增可选 `prefix`。

- **新增 `--module-root <dir>`（serve / build / openapi / test / migrate / exec / schema
  diff）**：在该目录子树内**递归**发现 `manifest.yaml`，命中即停（不深入，模块根互不
  嵌套）。模块身份改取 `manifest.yaml` 的 `name`——**目录名只作定位，不再参与身份**，
  monorepo / 存量仓库里的模块可以放在任意深度的目录下（如 `services/user/api/`）。
  与 `-d`/`--api-path` **互斥**（clap 层即报错）：两者都是「源码树根」。
- **`manifest.yaml` 新增可选 `prefix`**：该模块的 URL 前缀（进路由 pattern，可含 `/`
  分段如 `sys/user`）；**缺省或空串 = 用 `name`**。URL 由目录镜像改由前缀决定：
  `<prefix>/xxx/yyy/api.ts` → `GET <prefix>/xxx/yyy`；dev 与 release 同口径
  （dev 路由表按模块根建，不再按首层目录）。prefix 进路由 pattern 前过形状白名单
  （`illegal url prefix '<p>'`），且全局唯一——两个模块争同一条 URL 直接拒启。
- **`#/m/x` 别名解析按模块名（manifest `name`）而非目录名**，与 `--module-root`
  配套：嵌套布局下跨模块导入不再依赖目录名碰巧一致。**`#/m/x` 是跨模块导入的首选
  写法**（目录搬动不用改引用）；`#x` 锚本模块根不变。
- **fail-fast 收窄**：显式给了 `--module-root` 却命中 0 个 manifest → exit 1
  （`no manifest.yaml under module root … 下一步：…`，防 CI 假绿）；`--module-root`
  指向 release 树（含 `manifests.yaml`）→ exit 1 引导指回 src 树；`name`/`version`/
  `prefix` 在递归发现期即过白名单（要进产物目录名与路由 pattern，不留给运行期）。
- **S008 覆盖模块根嵌套**：模块根之下再出现 `manifest.yaml` 报 S008（嵌套会改写别名
  锚点）；模块名/前缀重名同样 fail-fast。
- **源码树内就地 build 不再撞车**：递归扫描整棵跳过 release 树（含 `manifests.yaml` 锁
  的目录）——否则 `dist/<m>-<v>/manifest.yaml` 的**原样副本**会把同一模块重复登记成
  第二个模块根（实测报 `declared in multiple module roots`）；S008 的 stray 扫描同口径。
- **修 `module_root_of` 符号链接误判（存量缺陷，`--module-root` 放大）**：referrer 来自
  file URL（已 realpath，macOS `/tmp` → `/private/tmp`），project_root 是原样 CLI/config
  路径——词法前缀比较把「明明在模块内」误判成「逐级上溯未找到模块根」（`oj openapi
  --module-root` 实测复现）。两侧 canonicalize 后比较（与 `ensure_within` 同款；
  canonicalize 失败的虚拟目录按词法前缀换根，保持两侧同形态）；openapi 的 dev/release
  内省 LoaderShared 同批改 canonicalize 口径。附带修掉 openapi 启动错误的双重
  `oj openapi: ` 前缀。
- **Windows：`strip_verbatim` 修 UNC verbatim 还原**（存量缺陷，本期负载化）。
  `canonicalize` 对网络共享返回 `\\?\UNC\server\share\...`，此前盲目剥 `\\?\` 得到
  `UNC\server\share\...`——无根锚的坏路径（`from_file_path` 建不出 URL、前缀比较全线
  失配）。现在正确还原为 `\\server\share\...`；`module_root_of` 的双侧 canonicalize
  在 UNC 部署（网络盘项目根）下依赖该还原。`resolve_to_segs` / S008 的 canonical
  兜底同批归一：不剥前缀时，verbatim 形态在 Windows 上永远剥不动一旁的非 verbatim
  路径（`to_file_path` 侧已剥），兜底退化成死分支。
- **兼容性**：不带 `--module-root` 时全部路径走今日语义——`-d src` 平铺树的构建产物
  （含 tgz 字节）与 `oj openapi` 生成物与 v0.1.84 **逐字节一致**（基线二进制对比实测）。

## v0.1.84

插件/FFI 层审计修复（七项：rabbitmq ×2、kafka、db 双插件、blob、kv、宿主 loader）。

- **bus(rabbitmq)：publish 复用 channel（修 channel 泄漏打满 channel_max）**。bus 面逐次
  publish 新建即弃 channel（lapin 2.5 的 Channel 无 Drop→close），约 2000 次后 broker
  杀连接——publish 全挂且该连接上全部推送订阅断线。现在与 mq 面同款复用通道
  （断线/失效自动重建），交换声明用的 channel 一并归入复用槽。
- **bus(rabbitmq)：推送订阅自愈（断连不再永久静默）**。消费循环遇连接/通道级错误此前
  `break` 永久退出——一次抖动即 topic 停摆到进程重启（排他自动删除队列随断连消失，
  停摆窗口内的消息一并丢失）。现在退避（0.5s 起、上限 10s、成功收信即重置）后重建
  队列+绑定+消费者；**首次**搭建仍同步执行并报错（宿主失败回滚语义不变）。
- **bus(kafka)：消费错误日志节流**。持续性错误（认证失败/集群失联）librdkafka 逐拍
  上报，此前逐条 stderr 刷爆 logs/——现在同一订阅 30s 至多一条，成功收信即重置。
- **db(mysql/postgres)：流式游标专用连接并发上限（8）**。typed 游标每条单开一条池外
  连接且原无上限——并发大结果集可打满服务端 max_connections（此后连池查询一并失败，
  全库不可用）。现在超限 fail-loud：`db stream_open: too many concurrent cursors
  (limit 8) — close or cancel running streams first`；游标收口（done/err/cancel/close）
  即释放配额；Any 回退路径走池不占闸。
- **blob：直传/上传 pump 增断连兜底 abort**。客户端断连/超时取消会丢弃 pump future，
  此前 finish/abort 都不执行——s3 multipart 留 orphan parts（持续计费）且插件侧会话
  条目永久泄漏。现在流式会话在场即持守卫，Drop 兜底 fire `put_stream_abort`
  （幂等）；显式错误路径与正常 finish 语义不变。
- **kv(redis)：expire 的 ttl 越 i64 拒绝**。`ttl_secs`（u64）此前 `as i64` 回绕，超大
  值变负数——而 Redis EXPIRE 负数即立即删键（静默错动作）。现在响亮报错。
- **宿主：泛型轴清单空 vtable 跳过**。`oj_plugin_axes` 声明 kind=GENERIC 且 vtable=null
  的畸形插件此前裸 cast 出空引用进注册表，首次 `axis()` 调用即 SIGSEGV——现在与 dlsym
  回退路径同款：告警并跳过该轴。

## v0.1.83

- **exec：回调/句柄形态支持 `stdin`（订正静默丢弃）**。`exec.run` 带 `onStdout`/`onStderr`
  的回调形态与 `exec.spawn` 此前把 `opts.stdin` 静默丢弃（子进程 stdin 恒 null）——同一 API
  两种形态行为分叉且不报错（`sh -c cat` 吃空输入仍返回 code 0）。现在三形态语义一致：
  一次性写入后关闭写端；子进程不读且输入大导致 write 阻塞由 supervisor 超时组杀兜底（与
  缓冲形态同窗口）。
- **exec：Wrapped 模板短参数由宿主 panic 改命名报错**。`cmd /c echo %${raw:NAME}%` 这类
  Wrapped 占位符收到「以前缀起手、后缀收尾，但总长比前后缀合计还短」的 argv token（如单
  字符 `%`）时，切片前不判长度直接 slice-index panic——JS 可触发的宿主 panic（500/毒化
  runtime）。现在并入既有失配报错 `template '...': token expects '%${...}%', got '%'`。
- **exec：句柄资源补真实的 `Drop` 兜底**。runtime 回收注释承诺的 `ExecHandleResource::Drop`
  此前不存在（只有显式 `close()`）——heap-limit 触发等异常丢弃路径不回池也不清资源表，
  孤儿子进程组要等到 supervisor 超时臂才被击杀（最长 600s）。现在 Drop 即发组杀信号，实现
  与注释一致。
- **SQL 构造器：表别名与聚合/CTE 别名同门校验**。`db.table("t").as("")` / join 表别名 /
  `"t as 9bad"` 此前不做形状校验，空串/怪形漏到 SQL 渲染（`FROM "t" AS ""`）换回一句看不懂
  的 DB 原生报错（租户表上还会拼出 `.tenant_id` 的迷惑限定列）。现在反序列化期报
  `illegal alias '<a>'`。
- **SQL 构造器：fromSelect 源 select 纳入归属守卫**。`guard_req` 此前不递归 `from_select`
  （`apply_tenant` 的递归在先）——`ownership_guard: deny` 下 A 模块可
  `db.table("自己的表").fromSelect(db.table("别人的表").select(...), ...)` 把他人模块的行
  搬进自己的表（等价明查会被拒，绕一层 fromSelect 即穿）。现在源 select 与 union/cte/
  条件子查询同列递归覆盖。
- **`oj openapi`：dev 模块目录名不再被误剥版本后缀**。`module_of` 此前不分 dev/release 一律
  剥首段 `<module>-<版本号>` 尾段——dev 目录树里 `src/preview-0.9/` 这类合法模块名被归到
  不存在的 `preview` 模块（tags / `x-oj-file` / 生成客户端分组全错）。版本剥离现在仅对
  release 直载表（`from_entries`）生效。
- **性能/去重**：URL 挂载命中复验与 `oj build --bundle` 的 sha256 改流式计算（此前把整个
  .tgz 读进内存才算摘要——512 MiB 产物即 512 MiB RSS 尖峰，复验每次 serve 启动每个 URL
  挂载都发生）；三处逐字重复的 hex 编码 helper 收敛为 `oj` crate 一份（`hex_encode`）。

## v0.1.82

- **SQL 构造器 v0.1.82：三项能力补齐，清零下游最后 4 处方言分支/裸 SQL 逃生口**。诉求来自下游
  模板（`_lifecycle/uninstall.ts` / `rate.ts` / `_shared/service/infra/query.ts` / `oplog.ts`）
  的五项需求评审（A 目录自省 / B 整表清空 / C 分页 / D count distinct / E like escape）+ 一条
  `orIgnore × fromSelect` 下游反馈（F）：
  - **D `count(distinct col)`**：`select([{fn:"count",distinct:true,field:"user_id",as:"c"}])`。
    聚合一行返回、不受 LIMIT 钳制——替换「`distinct().all()` 拉行 `.length` + `limit` 硬顶」
    的静默漏算形态（显式 limit 本就被 clamp 到 `max_limit` 默认 1000，`limit(100_000)` 实际
    只到 1000）。仅 count 支持；缺 `field`/`"*"` 报 `count distinct needs a field`，其他聚合
    带 `distinct` 报 `distinct is only supported on count`（显式拒绝，不静默忽略）；
  - **A `db.listTables(prefix?)`**（方言无关目录自省，新 op `op_db_list_tables`，归位 `db.rs`）：
    返回当前库全部业务可见表名（**含未登记 registry 的表**），按名排序，可选前缀过滤——SQL
    文本引擎常量 + 前缀经 `escape_like` 转义后绑定参数（`LIKE ? ESCAPE '|'`，'|' 不与任何方言
    字符串转义规则冲突）；sqlite 经 `sqlite_master`（substr 排除 `sqlite_*` 内部表），mysql/pg
    共用 `information_schema` 限当前库/schema，占位符经 `normalize_and_trace` 统一改写（PG
    `$n`）；`db` 与 `db.tx` 对象同签名。消除 uninstall 的 #1/#2 两个方言分支裸 SQL；
  - **B `db.table(t).truncate().run()`**（显式整表清空）：渲染 `DELETE FROM t`（sqlite 无
    TRUNCATE 语句，sea-query 的 TruncateStatement 不可移植）。**租户守卫照常注入**——租户表上
    只清当前租户（构造性 fail-safe，清不出租户边界），整库清空在 `db.asSystem` 下执行。用户
    自带 where 在租户注入**前**由 `validate_truncate` 拒绝（报 `truncate does not accept where`），
    `update` 携带 truncate 报 `update does not accept truncate`；JS 链层 `requires where` 门禁
    对 truncate 放行。消除 rate.ts 的 #3 逃生口（裸 `db.exec("delete from …")`）；
  - **F `orIgnore × fromSelect`（sqlite）明文化**：引擎在 v0.1.81 即构造期显式拒绝（sqlite 的
    upsert 子句只能跟 VALUES），本次把限制写进 api-manual（含错误/限制表）、sql-builder-guide
    §3.3 与 SKILL 陷阱速查，附绕行口径（裸 `db.exec("insert or ignore … select")` 及其
    NOT NULL/CHECK 静默跳过的数据面代价）；
  - **E 无代码**：`like` + `escape`（白名单 `! / | ~ # @`）与 `contains` 的字面/模糊匹配能力
    v0.1.81 已具备，本次写进迁移清单第 8 条（匹配字面 `%`/`_`）；
  - **C 引擎零改动**：分页 = 构造器原语（count 聚合 + limit/offset + contains）之上的模板层
    工厂函数（`scenarios.md` 场景 42 给了照抄实现），不在引擎加 `db.paginate`；
- **结构重构（行为不变）**：`src/bridge/query.rs`（5547 行）测试模块（3016 行）拆至
  `src/bridge/query_tests.rs`（`#[path]` 子模块），生产文件减半、保持构造器语义单一内聚；
  目录自省 op 归位 `db.rs`（库级 op 与 `op_db_query` 同类，SRP），`escape_like` 转 `pub(crate)`；
- **测试**：新增 6 个用例（count distinct 聚合/形状/两处门禁、truncate 清空/两处拒绝、
  listTables 含未登记表排序 + 前缀转义 %/\_ 字面量）+ `raw_sql_op_exits_are_pinned` 白名单
  增补；`cargo test --release -p only-js` 690 通过；
- **文档**：devkit 四件 + `sql-builder-guide.md` 逐条对齐（能力矩阵 +3 行、迁移清单 +4 条、
  场景 42、陷阱速查 +4 行、`sample/global.d.ts` 类型同步）。

## v0.1.81

- **db.table() 构造器补齐 7 项能力**（v0.1.81）——下游模板 `docs/sql-builder-missing-capabilities-pr.md`
  的 7 条诉求经复核后落地。诉求来源复核结果：1 条误报（动态 WHERE 已可用）、1 条部分误报
  （`select *` 仅「省略 select」可用）、1 条漏报（**表别名**，实为 notify.ts 的真正阻塞点）；
  **`expr` 任意表达式模板经四路评审砍除**（理由见设计稿 §13：PG 占位符为 `$N` 而非 `?`、
  字符白名单挡不住 `pg_sleep`/`load_file`、无下游真实需求举证、模板串迁移不可逆）。
  设计稿 `docs/plans/2026-10-19-sql-builder-capabilities-design.md`，
  实施计划 `docs/plans/2026-10-19-sql-builder-capabilities-implementation-plan.md`；
- **#1 模糊搜索根治**：新增 `contains` / `startswith` / `endswith` 三个 op（**全小写**，与
  既有 `gte`/`lte`/`isnull` 同族）。引擎内部统一转义 `%` `_` `!` 并渲染 `LIKE ? ESCAPE '!'`，
  **业务层零转义负担、零方言知识**。保留 `like` 的 `escape` 逃生舱（`len==1` + 白名单
  `! / | ~ # @`，**显式拒绝 `\`**——mysql 默认 `sql_mode` 下 `ESCAPE '\'` 即 1064），
  定位为高级/框架内部，不在 op 清单主行展示；
- **#2 join ON 值条件**：`join(t, [{left,right},{left,op,value}])`，可表达
  `ON r.broadcast_id = b.id AND r.user_id = ?`；op 限比较类（`contains`/`isnull` 等拒），
  value 过 `encodeParams`（BigInt 标记不丢）；
- **#3 字面量列**：`{lit: v, as: "x"}` 走绑定参数、按方言 `CAST`（sqlite 裸 `?` /
  mysql `CAST(? AS CHAR)` / pg `CAST(? AS TEXT)`）。**计算列请用现成的 `case`**
  （`{case:{when:[...],else:...},as:"x"}`），注意 op 拼写是 `isnull` 不是 `isNull`；
- **#4 幂等写入**：`orIgnore()` 与 `fromSelect(q, cols)`。
  **mysql 走 `ON DUPLICATE KEY UPDATE <pk> = <pk>` 而非 `INSERT IGNORE`**
  （后者会把 NOT NULL/截断等**所有**错误降级为警告，属静默数据损坏面；
  且 sea-query 该路径上游零测试、组合后疑似产出非法 `ON DUPLICATE KEY IGNORE`）；
  mysql 无主键表直接 Err；**`orIgnore` + `returning` 在 mysql 上直接 Err**；
  **注意三方言 affected-rows 不一致**（mysql 协商 `CLIENT_FOUND_ROWS` → 命中重复键返回匹配行
  1；pg/sqlite `DO NOTHING` 返回 0），**不要写 `if (n === 1)` 判定幂等**；
- **#5 全表 delete 不豁免**：守卫（`bootstrap.js` JS 侧 + `query.rs` Rust 侧）保持双层，
  本次未引入任何绕过路径；
- **#6 动态 WHERE**：新增 `whereIf(cond, c)` 糖（`undefined`/`null`/`false`/**空数组 `[]`**
  均跳过）；引擎侧新增 `Op::In` 空数组守卫（`IN ()` 直接 Err）；
- **#7 `select(["*"])`**：显式全列展开；`["*"]` 必须是唯一元素，
  **带 join 时直接 Err**（全列展开只出基表列，业务拿 join 列做授权判断会拿到 `undefined`）；
- **#8 表别名**：`db.table("x").as("b")` / `.join(..., "left")`，放开自 join。
  **仅 select/join 生效**，update/delete 带别名直接 Err（mysql `DELETE FROM t AS b`
  需 8.0.16+）。实现上引入 `TableRef` 类型并在入口一次归一化，
  **修掉了「别名会让归属守卫与租户守卫同时静默失效」的严重缺陷**
  （`owner_of("t as b")` → None → judge 放行；`scoped("t as b")` → None → 不注入 tenant）；
- **内部重构**：三个 `QueryReq` 遍历器（`guard_req` / `apply_tenant` / `validate_nested`）
  统一走 `child_reqs()` 单一出口，`INSERT … SELECT` 这条新嵌套边不再可能漏遍历
  （漏则跨租户读写 + 归属绕过）；`Op` 加 `class()` 消除三处重复的 op 子集判定；
- 文档：新建 **`docs/devkit/sql-builder-guide.md`**（SQL 构造器专题：能力矩阵 / 方言差异 /
  红线与逃生舱 / 迁移路径）；devkit 四件同步（详见下）。
  既有文档订正：`api-manual.md` op 清单 `isnull` 拼写、`select *` 说明、
  「union requires explicit columns」提示；
  **`SKILL.md` 原第 117 行「手写 ESCAPE 转义」条目已改写**（与新方案直接冲突）。

## v0.1.80（未打标签）

- `oj secret keygen` 新增 `--alg`（v0.1.80）：`x25519`（缺省，行为零变化）/ `ed25519`——为
  v0.1.75 的 `crypto.verifyEd25519` 补齐**作者侧密钥生成**（bundle 签名校验链路：发布方签 →
  安装方隔离舱验；此前作者只能手写 Node 脚本）。为什么不能复用 X25519：X25519 是密钥协商
  （ECDH）、做不了 Ed25519 签名，且 `verifyEd25519` 明确只收 32 字节原始公钥——算法族不同，
  必须分开生成；
- `--alg ed25519` 产出（`--out-dir`，覆盖拒绝沿用 `--force`）：`ed25519-private.pem`
  （标准 PKCS#8 `BEGIN PRIVATE KEY`，openssl / Node `crypto.createPrivateKey` 可直接读，
  0600 创建）、`ed25519-public.hex`（32 字节**原始公钥**的 64 hex 字符——**必须 raw 32B**，
  喂 PEM/SPKI 会抛 `key not hex/base64`）、`ed25519-public.fp`（sha256(rawPublicKey) hex，
  运维核对 / 信任库 mismatch diff 用）；
- 测试钉死：往返 smoke（keygen 产物 → ring 以 PKCS#8 重读并签名规范串 `<name>@<version>:<sha256>`
  → 标准 base64 无 pad → 真 bridge 里 `verifyEd25519` = true / 换 msg = false）+ 对抗面
  （64 hex 格式门、指纹独立重算比对、0600 权限、覆盖拒绝、两算法互不串扰、PKCS#8 标签
  不得混入密封标签）；args 解析面（缺省 = x25519、`--alg ed25519` 可解析、非法值 clap 拒）；
- 配套：devkit 四件同步（api-manual §secrets 与 §crypto 的 verifyEd25519 注 + 错误/限制表
  「Ed25519 签名密钥 ≠ 密封密钥」条、SKILL 陷阱速查、scenarios 场景 18 提示、README 版本行）
  + `docs/secrets.md`（§2/§3/§11）+ `docs/user-manual.md` CLI 行、`oj/Cargo.toml` 升 0.1.80。

- **fix（xtask smoke）**：`SourceHider` 残留处理补两种中断态——① **半途失败不还原**：`new`
  在 hide 序列中失败时 `Self` 尚未构造、Drop 接管不到，已隐藏路径（含仓库内两个 bootstrap.js）
  被留在缺失状态，后续任何构建当场报 `include_str` 找不到文件；现失败即就地还原。② **双份
  并存**：上次中断后 cargo 重新解包出 orig、孤儿 `.oj-smoke-bak` 同时在场，rename 撞非空目录
  报 os error 66、smoke 永远过不去；现认 orig 为真相（registry 目录由 crates.io 哨兵钉死）
  并清掉孤儿 bak。配套两个对抗用例钉死（部分失败还原 / 双份清障）。

## v0.1.79（未打标签）

- exec 模板占位符支持**字面前后缀**（v0.1.79）：占位符可被同一 argv token 内的字面量包裹——Windows `cmd /c echo %VAR%` 的 `%…%` 是 cmd 变量定界符、无法拆成独立 token，现模板写 `cmd /c echo %${raw:NAME}%` 即可（匹配取中间子串为绑定值、重建时以模板前后缀原样还原）；`${raw:}` 的 option-like / 绝对形态校验作用在**中间子串**上。此前这类模板在解析期即被拒（旧规则要求占位符占满整 token），Windows 上无法为 `echo %VAR%` 建模；
- Windows 上 exec 的输出形态文档化（**用户可见行为补录，非行为变更**）：`cmd /c echo` 恒以 CRLF 收尾、`cmd /c type <file>` 原样吐文件字节（不补行尾）；exec 返回子进程**原始字节**、不做 CRLF→LF 归一（与 `Deno.Command.output` / Node `child_process` 同口径）——跨平台文本比对请用 `trimEnd()` / `split(/\r?\n/)`，别写死 `"\n"`；
- Windows 子进程输出是本地代码页（GBK / CP1252），含非 ASCII（中文路径 / 报错 / `ping` 本地化文案）时即落 `exec: stdout is not valid UTF-8`（stderr 同文案）——要 UTF-8 输出，把 `chcp 65001` 写进 `cmd /c` 语句；此为 Windows 控制台既有行为，非 oj 限制；
- 配套：devkit 四件同步（api-manual §6「Windows 平台命令形态」两条 + 错误表非 UTF-8 条目、SKILL 陷阱速查两条、scenarios 场景 39/40 各一条、README 版本行）、`oj/Cargo.toml` 升 0.1.79、`cargo xtask build` 归置 `bin/devkit/`。

- **文档订正（v0.1.78 描述与实现不符，实现未动）**：带 `onStdout`/`onStderr` 的 `exec.run` **实际返回 `{ code, stdout, stderr }`**（实现把全部分块攒在内存后 merge，只是解码改走**有损** `TextDecoder`、非法 UTF-8 变 U+FFFD 而**不抛**）——此前 api-manual / scenarios / devkit README 写的是「返回 `{ code }`，不缓冲整段」，两处都不准确；**真正不占内存、拿原始字节的只有 `exec.spawn` 逐块消费**。同一批还订正：`exec timed out` / `output limit exceeded` / `not valid UTF-8` 三条**只在无回调的缓冲形态抛**，回调与 `exec.spawn` 形态不抛、只把 `code` 打成 137（超大输出被截断）——别用 `try/catch` 的成功当「跑完了」；`opts.stdin` **只有无回调的 `exec.run` 支持**（spawn / 回调形态的子进程 stdin 恒 null，传了静默丢弃）；流式逐块解码要复用同一个 `TextDecoder`（逐块 new 会在块边界把多字节切坏）。配套：unix 面新增 S12 三形态对抗用例（缓冲抛 / 回调有损不抛 / spawn 原始字节不抛），devkit 四件同步 + `cargo xtask build` 归置 `bin/devkit/`；
- **fix（Windows CI）**：`exec_bdd_main_scenarios_windows` 的 S4（env 白名单可见性）报 `NotCapable: exec template ambiguous: argv matches 2 authorized templates`——夹具同时配了 `cmd /c echo ${raw:word}` 与 S4 用的 `cmd /c echo %${raw:NAME}%`，而裸 raw 是 `%…%` 包裹 raw 的**超集**：上一条能力落地前 `%${raw:NAME}%` 在解析期就失败、从未走到匹配期，落地后 `%VAR%` 形态 argv 首次同时命中两条。**生产语义未动**（命中 ≥2 即歧义拒绝、不静默择一是设计约定），改的是夹具：`cmd /c echo` 家族改为每种取值一条全字面模板。同时新增**平台无关**单测 `windows_fixture_templates_are_unambiguous`，直接对夹具模板表断言「每个场景 argv 恰命中 1 条」+ 反例钉死「同位置裸 raw 与 `%…%` 包裹 raw → `Ambiguous{count:2}`」，把这类只能由 Windows CI 暴露的缺陷挡在 unix 面；另修 `exec_bdd_streaming_scenarios_windows` 的 SS8——上一版收敛行尾期望值时漏了这一处（仍写死 `"compat\n"`，而 cmd echo 恒 CRLF），现改经 `echo_out`；
- **fix（Windows CI）**：`src/bridge/exec.rs` 两个 `#[cfg(windows)]` BDD 用例的行尾期望值此前散落在 8 处字面，修完一处下一处接着红。现两处夹具一律经新增的「行尾真相源」拼装——`s1_cat` 的期望值与写入文件的 `IN_TXT` 同源（`type` 不补行尾），echo 类断言一律经 `echo_out`（cmd 的 `echo` 恒补 CRLF）；大文件夹具（10MiB）显式 `timeoutMs: 40000`，避免 `cmd /c type` 在慢机器上让 30s 缺省先到、把「输出超限」误呈为「超时」。生产代码未改。

## v0.1.78

- exec 流式形态（v0.1.78）：`exec.spawn(argv, opts?)` 返回句柄 { rid, pid, stdout, stderr, kill, exit }，stdout/stderr 为 `AsyncIterable<Uint8Array>`，`for await` 逐块消费、`h.exit()` 等退出码、`h.kill()` 整组击杀；`exec.run(argv, opts?)` 扩展 `onStdout`/`onStderr` 回调（增量转发、返回 `{ code }`，不缓冲整段），无回调时与 v0.1.75 行为 / 返回形状完全一致；
- 共用 opts（timeoutMs 缺省 30_000、硬上限 600_000 钳制；stdin 一次性写入后关写端）；背压经有界 mpsc（16 槽 × 8KiB）实现真实子进程背压——不消费流则子进程在输出填满管道时阻塞，非 bug；
- 句柄 rid 进 OpState.resource_table，close（JS 释放 / runtime 归还 / 异常丢弃）同步整组击杀子进程，杜绝跨请求 / 租户泄漏与 next_rid 回绕 panic；rid 仅本 runtime 可达，只能 kill 自己 spawn 的会话；
- 输出 10MiB 上限、超时整组击杀、UTF-8 强制解码、cwd = fs.root、env 空表等硬限制与缓冲形态一致；复用全部既有安全闸门（per_module 授权、argv 模板白名单、`${path:}`/`${raw:}` 占位符、整组 kill）；
- 配套：devkit 四件同步（api-manual §6 新增「exec 流式形态」小节 + 错误/限制表、scenarios 场景 39/40、SKILL 三条陷阱）、`oj/Cargo.toml` 升 0.1.78、`cargo xtask build` 归置 bin/devkit/。

## v0.1.77（未打标签）

- `mounts[].api` 支持 `http(s)://` URL：装配期拉取「dist 根 tarball」并解压到内容寻址缓存（`<cache>/<sha256>/`，`cache` 缺省 `<config_dir>/.oj-cache`），以 release 语义服务；完整性锚 = 声明 `sha256`（64 hex），下载内容 sha256 不符即拒启（防篡改 / CDN 漂移）；产物根含 `manifests.yaml` 才视为合法 dist 根；
- 解压器逐条目 fail-fast：拒绝 tar-slip / 符号链接 / 特殊文件 / pax·gnu 元数据，并对下载量（512 MiB）/ 解压总量（4 GiB）/ 条目数（10 万）/ 单条目（1 GiB）设上限防炸弹；命中缓存按 sha256 复用、损坏自动重拉；per-sha256 互斥串行化同 URL 物化；
- `oj build --bundle`：把整棵 dist（manifests.yaml + 各 `<module>-<version>/`）打成空前缀 tarball `<out>/<name>.tgz` 并打印 sha256，供上面的远程挂载声明完整性锚（手工等价 `tar czf app.tgz -C dist .`）；
- `--api-path` CLI 不接受 URL（远程挂载的 sha256 上下文只在 config 声明期存在，CLI 折叠期无此上下文 → 报错引导走 config）；
- `MountConf` 派生 `Default`，`validate_mounts` 新增 URL scheme（仅 http/https）+ 必带 64 hex sha256 校验、本地 Windows 风格路径（如 `c:/dist`，无 `://`）按本地目录处理；`reqwest` 由 dev-dep 提升为发行依赖（mount_fetch 跑在生产 serve 路径）。

## v0.1.76

- `http.module`：模块路由分发注入只读模块身份 `{name, version}`（dev 版本取 `src/<m>/manifest.yaml`，release 取 `dist/<m>-<v>/manifest.yaml`）。判定依据是 handler 文件所在模块目录而非请求来源——无模块上下文（任务桥 / WS 帧 / `run_with` / 启动期内省）为 `null`；页面 meta 合成派发在模块目录内有值；
- 只读语义：返回对象已 `Object.freeze`——strict（ESM / api 文件 CJS 包装）下写 / delete 抛 `TypeError: Cannot assign to read only property …`，`require()` 引入的 CJS 代码（sloppy）写它静默无效。两条路径都改不了框架授信面（跨模块表归属守卫 / bound_db 重定向 / 平台特权换装）——JS 只持 `op_http_info` 快照拷贝；
- release 装配新增 manifest version 与目录后缀 `<module>-<version>` 一致性 fail-fast：错位 / 手改的 dist manifest 不再让 `http.module.version` 与真实加载版本静默不符；
- 配套：devkit 四件同步（api-manual §6.1 + 错误/限制表、SKILL 三条陷阱、scenarios 场景 36、README per-version 段）、`sample/src/user/module-info/api.ts` 演示端点、e2e dev/release 双模式 + 对抗性冻结探测（含 `require()` sloppy 路径）。

## v0.1.75

本版承载「ojm 后端原生化」批次（设计稿与实施计划见 `docs/plans/2026-10-16-ojm-native-exec-*`）。

- `crypto.verifyEd25519`：Ed25519 验签原语（格式错抛错、验签不过 false）+ `crypto.sha256Hex` 支持二进制入参；`crypto.md5Hex` 加入（同分流：string 走 UTF-8、Uint8Array/ArrayBuffer 走原始字节，其余抛 TypeError；**MD5 已密码学破损，仅限非安全场景**）；
- `exec.run`：外部命令原语（`platform.exec` argv 模板白名单 + 路径占位符校验，缺省全 deny）；
- `platform:` 配置段：平台特权模块（modules）与授权路径根（trusted_paths），特权面 = reloadConfig；
- `server.reloadConfig()`：配置热更进程内触发（与 `POST _system/config` 同一处理体；`platform`/`fs` 段变更归 restart_pending）；
- `yaml.parse` / `yaml.stringify`：YAML 读写原语（节点/别名/深度三预算防炸弹）；
- `oj migrate`：`--format json`（逐模块成败 + 错误脱敏）+ `<module>-<version>` 定向目录。

## v0.1.74

**fix（introspect/d.ts）：`.response` 空值语义统一 + 保留键提示。**
/code-review 复核 v0.1.72 发现两处边界不一致，本版收敛：

- **null 视为未声明**：v0.1.72 平级 `.response` 链用 `!== undefined` 判定，`.response = null`
  会胜出优先级链并在装配期被 audit 以「schema must be an object」loud 拒绝；而
  `.schema.response` 合并走 truthy 检查，falsy 值被静默跳过、让组级违背文档优先级顶替。
  两通道现统一为「undefined/null = 未声明」：回落继承链与占位行为；声明了但非法
  （如布尔 schema）照旧装配期 fail-fast，不静默跳过优先级。
- **`global.d.ts`**：`Object.response` JSDoc 补保留键警告（组对象上的 `response` 被当
  声明读走，命名嵌套子组会静默不产生路由——与 `schema`/`route` 相同）；驳回「类型
  放宽到 `| boolean`」建议（审计契约本就拒非对象，TS 侧保持更窄才是对的）。

## v0.1.73

**fix（openapi）：`del` 动词归一为 `delete` 操作键。**
OpenAPI 3.x 的操作键只认标准 HTTP 方法，而 oj 运行期的删除动词是 `del`
（serve `DELETE`↔`del` 映射是既成事实，`serve/src/routes.rs`）——`oj openapi`
此前把动词名原样写进操作键，产出非法的 `"del"`：严格 OpenAPI 工具 / 生成器报错或
忽略，下游 `__client` 生成 `delXxx()` 而非 `deleteXxx()`，且对手工修正过的存量
`openapi.json` 必然 `--check` 漂移。本版在 `generate` 内一处归一：

- `del` → `delete`，其它动词原样；`operationId` / `summary` / path 键三处同源，
  同步归一（`del_x` → `delete_x`）。
- 仅影响 OpenAPI 输出；serve 运行期 wire 映射不变。
- 兼容性：存量手工 `"delete"` 与归一输出一致，`--check` 不再漂移；下游 client
  方法名 `delXxx` → `deleteXxx` 为一次性重命名（业务调用点需同步改名）。

## v0.1.72

**feat（openapi/introspect）：响应契约可在 `.schema` 之外的平级 `.response` 声明。**
此前出参（`json.ok(data)` 的 data payload）只能写在 `.schema.response`，入参与出参混在同一
对象里。本版新增与 `.schema` **平级**的 `.response` 声明位（动词级 `v.response` / 组级
`obj.response`，组级沿嵌套层层继承）：

- 生效优先级：**动词 `.response` > 组 `.response` > 动词 `.schema.response` > 组 `.schema.response`**。
- `oj openapi` 生成 `responses.200.content` 的逻辑完全不变：仍取最终生效的 response 作
  data payload，外裹 `{code,msg,data}` 信封；任何位置都未声明时保持占位
  `{ "200": { "description": "OK" } }`（无 content）。
- `.schema.response` 继续生效，存量零破坏；两位置并存时 `.response` 优先。
- 动机：`.schema` 只放入参、出参独立声明，匹配「handler 逻辑与契约分离 / 多文件」的演进方向。
- 实现：`introspect_module` 的 JS 内省脚本新增 `gresp` 继承链，胜出者写回 `schema.response`
  透传（浅拷贝写回，防共享引用污染同组兄弟动词）；`openapi_cmd` 零改动。

## v0.1.71

**docs（contract）：`.schema` 表达力边界显式化 —— zod 对照表 + 不支持清单。**
下游要拿 `openapi.json` 生成 zod（`contract.ts` → `.schema` 迁移的前提之一），必须先知道
oj 能表达什么、不能表达什么。本版不改任何行为，只把边界**写死并钉进测试**：

- **支持清单 → zod 映射表**：`type`（含类型数组 `["string","null"]` → `.nullable()`）/
  `required` / `properties` / `items` / `additionalProperties: false` → `.strict()` /
  `minimum`·`maximum` / `minLength`·`maxLength`（按**字符数**算）/ `pattern` / `enum`
  （数值按值比较）/ `nullable` / `minItems`·`maxItems` / `default`（oj 侧纯注解，不填值）。
- **不支持且 fail-fast**：`$ref` / `oneOf` / `allOf` / `anyOf` / `not` / `format` /
  `patternProperties` / `dependencies`，以及 JSON Schema 的 `if`/`then`/`else` / `const` /
  `contains` / `propertyNames` / `uniqueItems` / `exclusiveMinimum`·`exclusiveMaximum` /
  `multipleOf` / `maxProperties`·`minProperties`；zod 侧的 `refine` / `transform` /
  `discriminatedUnion` / `record` 同样写不了。
  - **联合类型 / discriminated union**：改用「可选字段 + 单形态」，判别逻辑进 handler。
  - **`format`（email / date-time / uuid）**：改成 `pattern`（它是唯一的字符串形状约束手段）。
- **跨语言红线写进文档**：`pattern` 是 Rust regex ≠ ECMA-262，下游搬进前端 zod 时，
  Rust-only 语法（lookahead / 反向引用）要么编译失败、要么**语义漂移**——后者更危险：
  Rust 拒的字符串在 JS 放行 = 前端校验被绕过。建议只写两边都成立的保守正则。
- **下游 codegen 三条注意事项**：属性名 / `enum` 元素 / `default` 值都是任意 JSON 字符串，
  必须 `JSON.stringify` 后嵌入，不得裸插值；`required` 项**可能不在 `properties` 中**
  （JSON Schema 允许只声明必填不约束类型），取值前先判存在。

新增 `dsl_boundary_is_exactly_the_documented_zod_subset` 钉死「白名单全集放行 +
不支持清单逐条 FAIL FAST」——没有第三种「静默降级」。devkit 四件已同步
（`api-manual.md` 新增「表达力边界：与 zod 的对照表」、`SKILL.md` 陷阱速查补
「写不了」两条、`README.md` 更新日志）。

## v0.1.70

**feat（contract）：`.schema` 新增 `response` 响应通道 —— 入参与出参同一处声明。**
下游 `oj-module` 要把契约权威源从 `contract.ts`（zod / `defineApi`）迁到 handler 的
`.schema`，前提是 oj 能同时表达出参。选 `response` 而不是另挂 `.responseSchema`：
与 `params`/`query`/`body` 同处一个 `.schema` 对象内 = 同一处声明、同一趟内省、
同一份落盘（`RouteRow.schema` 本就整对象透传），省掉一个特殊性而不是补回三个。

- **只声明、不校验**：运行期**不**校验响应——响应由 JS 产生，校验失败时请求已执行完、
  无处可去；把出参变成硬约束会让「少返回一个字段」升级成 500 级故障。它是**文档与
  生成真源**，不是守卫。
- **声明合法性照旧 fail-fast**：关键字白名单 / 类型字面值 / `pattern` 可编译，写错即失败。
- 组级合并与入参**不同**：`response` 走「动词级整体覆盖、无则继承组级」，不做
  `required` 并集 / `properties` 逐键覆盖——响应是动词各不相同的，组级必填被某动词
  继承会让文档声称返回并不存在的字段（假真源）。
- 组级 `mergeSchema` 不再给没声明的通道凭空注入空 `required` / `properties`
  （进 openapi 是噪声）；`Object.assign` 改对象展开，避 `__proto__` 键改到原型上。

**feat（openapi）：`responses.200` 落地 + 产物带模块归属 `tags`。**
`oj openapi` 不再是「只有请求侧的半份文档」，且成为下游 `__client` 生成的**唯一输入**
（上游不再生成 TS 代码——前端布局 / zod 版本都属下游约定，不该硬编码进平台件）。

- `response` = `json.ok(data)` 的 **data payload**；oj 的 wire 恒为
  `{code,msg,data}`（`src/bridge/envelope.rs`），故生成物**外裹信封**——公开产物不该对
  字节撒谎。`json.raw` / `json.stream` / `json.sse` 端点绕过信封，**不要**声明 `response`。
  未声明 `response` 的端点保持占位 `{"200":{"description":"OK"}}`（旧行为不变）。
- 产物自带 `x-oj-response-enforced: false`：免责写进 artifact，而非只写手册——下游**不得**
  把 `response` 当脱敏 / 裁剪边界。
- operation 级 **`tags: [<module>]`** + spec 根级 `tags`：生成代码必须知道模块归属，
  光有 `operationId` 不够。用标准 OpenAPI 分组字段（通用工具同样按它归组）；
  release 的 `<module>-<version>` 会剥掉版本后缀（`my-module` 这类连字符名不误剥）。
- `x-oj-file` 改**相对 api 根**路径：产物是公开文件，带本机绝对路径属信息泄露，
  且换机器就不可比。

**feat（contract）：`.schema` 顶层通道白名单 —— 拼错通道从此启动即失败（行为收紧）。**
`.schema` 顶层只允许 `params` / `query` / `body` / `response`；其余键（拼错的 `param` /
`bodys` / `responce`，或 `title` / `$schema` 之类）装配期**硬失败**。
以前这类键被静默忽略——接口一直在裸奔，而「声明了但没生效」是本项目最重的缺陷类。
报错带 method / pattern / handler 链 / 相对文件。**不要用 `server.schema_validation: false`
绕**：该开关只关「是否执行运行期校验」，声明合法性审计**不受它影响**（逃生门是给
「规则误杀合法流量」准备的，不是给代码写错准备的）。

**feat（openapi）：生成期两道新 fail-fast。**

1. **声明合法性审计**：`oj openapi` 以前完全不审计，坏契约会原样进 spec——而现在
   openapi.json 是下游代码生成的唯一输入。审计收口为 `RouteTable::audit_schemas()`，
   `oj serve` 装配 / `oj build` 落盘 / `oj openapi` 生成**三处同口径**（release 的
   `routes.js` 可能来自第三方 `.tgz` 模块，其 `.schema` 属构建期不可信输入）。
2. **operationId 唯一性**：`/user/profile` 与 `/user-profile` 会派生出同一个
   `user_profile_get`，下游按它命名符号会静默互相覆盖 → 生成期拦死。

**feat（contract）：`properties` 键名禁 `__proto__` / `constructor` / `prototype`。**
openapi.json 是下游生成 TS/zod 的输入，属性名会原样变成生成源码里的键——这三个名字
生成的字面量对象会改到原型上（与 `legal_handler_chain` 对 handler 链段同口径）。

新增用例：`response` 各路径审计 / 组级整体覆盖 / 运行期不拦请求（e2e 反向击穿）/
拼错通道在 `schema_validation: false` 下仍启动失败（e2e）/ envelope 与占位回归 /
模块 `tags` / operationId 重复 fail-fast / `rel_file` 不带绝对路径。
devkit 四件与 `docs/openapi-guide.md` 已同步（响应通道章节、`responses` 不再占位、
陷阱速查补白名单收紧与「不要用开关绕」）。**本版未打标签**（与 v0.1.71 同批提交，
只发 v0.1.71——升级即从 0.1.69 直接到 0.1.71，两版内容一并到达）。**本版未打标签。**

## v0.1.69

**fix（serve）：--daemon 子进程直连随包 glibc + 启动成败回传父进程（两项）**。
Linux 自带 glibc 发行包的 daemon re-exec 原走 `<bin>/oj` 启动器脚本：kernel 按
shebang 拉起**系统 /bin/sh**，DIR 计算还要 fork 子 shell exec `readlink`/`dirname`
——整段中间层都是系统 glibc，宿主这段任何异常（sh 变体 / coreutils 缺失 / exec 受限）
都让 daemon 子进程死得悄无声息（stdio 已指 /dev/null，父进程又「spawn 成功即报
daemonized」秒退，真因不可见）。两项修复：

1. re-exec 改为**直接 exec 随包 ld-linux + `<bin>/oj.bin`**（`OJ_BUNDLED_LD` 上溯两级
   得 `<bin>`）：子进程从 fork 后第一个 exec 起全程跑随包 glibc，链条零系统组件；
   `oj.bin` 缺失回退启动器脚本，非打包形态照旧 `current_exe`。
2. **就绪管道**（父读子写，写端 fd 号经 `OJ_DAEMON_READY_FD` 随 re-exec 传给孩子）：
   子进程监听绑定后回传 `ok`，启动失败回传真因；父进程等 30s——`ok` → 照旧打印
   daemonized 退 0；子进程启动期退出 → **带真因报错并非零退出**（不再假成功）；
   超时但存活 → 提示看 server logs。`run()` 拆出 `run_inner` 包装回传，非 daemon
   场景零行为变化。

**fix（contract）：query/param 数值 `enum` 误杀合法浮点值（根因修复）**。
`InputContract` 校验器对 `enum` 成员判定直接用 serde_json 的 `==`：query/param 经强转，
`number` 声明会得到 `Float(1.0)`，而契约字面量 `enum:[1,2]` 被解析为 `PosInt(1)`——
`Float(1.0) != PosInt(1)` 导致合法值被 `must be one of` 误拒（报 `got 1.0`）。改为数字按
**数值**比较（`numeric_eq`：两边整数精确比对、含浮点则按 `f64` 归并，使 `1 == 1.0` 成立、
`1.5` 仍不命中）。`type:"number"/"integer"` 两种声明下的 `enum:[1,2]` + `type=1` 均通过，
非成员（`type=1.5` / `type=3`）仍被拒。新增 `numeric_enum_in_query_matches_coerced_float`
钉死回归。无新 API / 报错文案，但 `api-manual.md`「入参契约 `.schema`」补数值枚举按值比较说明、
`SKILL.md` 陷阱速查新增对应一行、`README.md` 更新日志补 v0.1.69 条目（devkit 四件已同步）。

**test（oj-db-mysql 0.1.1）：MySQL affected-rows 语义契约测试（env-gated 真库）**。
下游（oj-wiki P4 评审）曾按裸 MySQL 文档语义推演「同值重复 UPDATE 得 0 行 ⇒ 重复已读
403」——该前提在 oj 栈上不成立：oj-db-mysql 的 typed 池经 sqlx 连接时协商
`CLIENT_FOUND_ROWS`（sqlx-mysql `MySqlStream::with_socket` 默认请求、与服务端广告取
交集），UPDATE 的 `rows_affected()` = **匹配行数**，与 sqlite `changes()`、pg 命令标签
同语义（不带该 flag 的裸客户端才是「实际变更行」）。新增
`real_mysql_update_affected_rows_counts_matched_not_changed` 钉死契约：同值重复
UPDATE → 1、WHERE 不匹配 → 0、真实变更 → 1——池构造被改（自定义 ConnectOptions 丢
flag）或 sqlx 升级改默认即红。插件 version 0.1.0 → 0.1.1（自本节起，插件涉及调整
必须 bump 插件自有 version）。

**devkit 同步**：api-manual §6 DML 节新增「受影响行数的三方言语义」——三方言矩阵
（mysql 协议原生默认「实际变更行」、oj 运行时协商 `CLIENT_FOUND_ROWS` 后与 sqlite/pg
一致为「匹配行」）+ 「先断言再写、行数不读」的跨引擎幂等写范式与代码；SKILL.md 陷阱
速查新增对应一行。api-manual §1 `--daemon` 描述补就绪等待 / 失败回传 / 随包 glibc
直连三项行为；SKILL.md 陷阱速查新增「`daemon child exited during startup`」一行。

**feat（scripts/install.sh）：第二位置参数指定安装位置，且须已存在且为空（安全约束）**。
安装位置可由第二位置参数显式指定（优先级高于 `OJ_INSTALL_DIR`），用于隔离安装；该目录
必须**预先存在且为空**，否则报错退出——脚本**不会主动清空 / 删除**目标，避免误指向含数据
目录被整体覆盖。默认安装目录（`~/.local/share/oj`）仍走 `mkdir -p` + 合并的旧升级语义。

## v0.1.68

**fix（sample）：`_shared/search.ts` pg 分支占位符与 `ts_headline` 调用修复（pg 真库验证首次跑通）**。
search 共享模块沿用 v0.1.61 的「pg 自写 `$n`」旧约定，与 v0.1.67 的统一占位符正面相撞：
likeFallback 多字段 OR 全写 `$1` 却绑 N 个参数、pg FTS 非 highlight 路径 `$1` 出现两处绑
2 个 → pg 上 `search.query` 一律报错（`placeholder count 1 != params N`）。
改为三方言统一 `?` 交宿主改写（删除 `P` 方言分支，highlight 与否绑定数 3/2 一一对应）；
顺带修 `ts_headline` 调用——原样照抄 sqlite `snippet()` 的七位置参数签名（PG 实际签名
`(config, document text, query, options 单字符串)`，document 须拼回原文而非 tsvector），
pg 高亮此前从未可用。**大小写语义对齐**：pg 的 `LIKE` 大小写敏感（sqlite LIKE 对 ASCII
不敏感、mysql 默认 collation 为 CI），likeFallback 在 pg 分支改用 `ILIKE`（同样支持
`ESCAPE` 子句），三方言短词回退行为一致。新增三方言真库回归
`search_shared_module_on_real_dbs`
（多字段表验证绑定数 × FTS 非 highlight/highlight × 2 字/1 字 LIKE 回退 × remove 后
零命中 × 大小写混合查询——LIKE 回退与 FTS 两路都覆盖；sqlite 内存库常跑，pg/mysql 需设
真库环境变量）。

**devkit 四件同步**：api-manual 限制表补 search pg 修复与 ILIKE 说明；SKILL.md 陷阱速查
新增「pg 上 `search.query` 报 `placeholder count 1 != params N`」一行；另对四件做了一轮
表述通用化清理（如「腿/钉死/口径」等内部说法改为通用表述，不改变任何技术含义）。

## v0.1.67

**feat（db）：`?` 成为三引擎统一绑定参数占位符——postgres 由宿主自动改写 `$n`**。
裸 `db.query` / `db.exec` / `db.stream` / `db.tx` 的 SQL 里写 `?` 即可跨 sqlite / mysql /
postgres 跑通，业务代码无需再按 `db.dialect()` 分支渲染占位符（修复 postgres 上
`?` 报 `syntax error at end of input` 的原始报障）。改写发生在宿主 op 层单漏斗
（`normalize_placeholders`，跳过字符串/标识符/注释/dollar-quote 引用区，
`?|`/`?&`/几何 `?x` 运算符豁免，`$n` 按最大序号续接），对构造器路径与 db 插件透明；
计数不匹配 fail-loud（仅 postgres：`placeholder count N != params M` + 正解 hint）；
sql_trace 记原始 SQL 不受影响。三类人群升级说明：

1. **一直写 `?` 的用户**：postgres 报错就此修复，存量代码零改动；
2. **一直写 `$n` 的用户**：继续有效，无需任何修改——`$n` + `?` 混用时 `?` 按已有
   最大序号续接（`where a = $1 and b = ?` → `b = $2`）；
3. **用 `?|` / `?&`（及几何 `?#`/`?-`/`?<`/`?>`/`?=`/`?~`）的用户**：不受影响，
   运算符形态的 `?` 一律豁免。

已知限制（详见 api-manual「统一占位符」节的行为矩阵）：PG 下 **jsonb 裸 `?` 存在性
运算符 + 带参** 与占位符无法区分，会被改写导致静默错绑——一律改用
`jsonb_exists(doc, 'key')`（空参语句不受影响）；`E'…'` 转义引号内的 `?` 已感知、不受改写。
计数 fail-loud 仅 postgres 触发，sqlite/mysql 的占位符/参数数不匹配仍由引擎执行期报错。

**fix（测试基建，顺手修复的存量假绿）**：`next_seq_first_use_inside_tx_on_real_db` /
`stream_matches_query_on_real_db` 两个 env-gated 用例误用 multi_thread flavor——
deno op 内 `deno_unsync::spawn` 断言 CurrentThread，env 一设即 SIGABRT；它们自写下起
从未真跑过（env 未设静默 skip）。改 current_thread 后在真库上修活。

**devkit 四件同步**：SKILL.md / api-manual.md / scenarios.md / db-guide 中六处
「pg 用 `$1`」旧表述全部反转为「统一 `?`」；api-manual 新增「统一占位符」节
（三 DSN 示例 + PG × JSONB `?` × 参数行为矩阵 + 错误口径分列）。

## v0.1.66

下游（oj-wiki P3 方言攻坚，MySQL 8.4.11 / PG 16.15 实机验证）反馈五项，本版全量修复：

**fix（bridge.query）：构造器 SELECT 在 mysql 误路由 LAST_INSERT_ID 分支 panic（Critical）**。
`op_db_query_build` 曾以 `rows && dialect == MySql` 判定两步取 id——SELECT 也是行集，
于是 mysql 上任何 `db.table(...).select()` 都进 exec 分支、`returning[0]` 空数组越界
panic，请求挂死（HTTP 000），**mysql 部署整体不可用**。执行路由抽出纯函数
`ExecRoute`（Rows / LastId / Affected），**仅 `insert + returning 非空 + mysql` 才进
LastId**；单测矩阵钉死「Select + mysql 必走行集」防回归。

**fix（seed）：语句前置注释行不再绕过方言改写**。`;` 朴素切分后 chunk 以 `--` 注释打头时，
`translate_insert` 的「INSERT 起头」判定落空，`INSERT OR IGNORE` 原样下发 mysql → 1064。
改写判定前剥前置 `--` 行注释（命中改写输出剥注释语句，未命中原样透传）；单测覆盖多注释行、
尾随注释保留、纯注释 chunk。

**fix（sample）：search 短词 LIKE 回退统一 `ESCAPE '!'`**。`ESCAPE '\'` 在 mysql 默认
sql_mode 下反斜杠吃掉收尾引号 → 1064（pymysql 服务端实锤；HTTP 层此前被上项 panic 遮蔽，
修复后会以 500 暴露）。`likeEscape` 同步转义 `!`/`%`/`_`（`!` 双写），三方言单一代码路径，
对 `NO_BACKSLASH_ESCAPES` 免疫。

**fix（bridge.stream）：`json.stream().write()` 兑现二进制宽契约**。JS 分发器曾把
`ArrayBuffer`/类型化数组/`DataView` 直传 `op_stream_write_bytes`，而 deno_core `#[buffer]`
只认 `Uint8Array` → TypeError（手册 0.1.65 已承诺宽契约、实测仅 `Uint8Array` 可用）。
分发层转换后进 op（ArrayBuffer → `new Uint8Array(c)`；view → 按 buffer+offset+length
取 `Uint8Array`）；桥接测试钉死四种形状逐字节无损 + string 仍走文本通道。

**fix（config）：订正 seed 方言范围 stale 注释**。`db` 段注释曾写「seed 仅 default 为
sqlite 时重放」，与实现（三方言均重放）相反——下游曾据此误列炸点。同步订正 devkit
api-manual 同款矛盾陈述。

## v0.1.65

**feat（bridge.stream）：二进制流写出 + 文件名响应头**。下游（如 wiki 附件下载）可经
`json.stream` 流式回源**字节**，不再被迫 302 到免鉴权 blob 路由。`write` 按入参类型分发：
`Uint8Array`/`ArrayBuffer`/类型化数组走新增 `op_stream_write_bytes`（通道本就是
`UnboundedSender<Bytes>`，原 `op_stream_write` 仅收 UTF-8 文本导致二进制失真）；其余仍是
UTF-8 文本（CSV/JSON/SSE 行）。`json.stream({ fileName })` 写入 `content-disposition:
attachment; filename*=UTF-8''<encoded>`，浏览器另存为原名而非安全化名。

**feat（contract）：`.schema` 白名单放开 `default`**。`default` 是标准 JSON Schema 注解关键字、
无校验语义，加入 `SUPPORTED_KEYWORDS` 后 handler 可声明 `default` 而装配期不再 FAIL FAST；未知
关键字仍硬失败（静默跳过会让声明成谎话）。应用层缺省钳制与之并存，不冲突。

**fix（sample._platform.search）：短词跨方言一致 + FTS 触发器陷阱根除 + mysql 高亮 N 查询**（下游 vendor 源）。
- 短词（<3 字符）回退统一为共享 `likeFallback`：trigram/ngram/tsvector 对短词静默零命中，现三
  方言都对基表 `LIKE`（复用 `likeEscape`）回退，消除方言行为分叉。
- sqlite `index()` 由 `INSERT OR REPLACE` 改为「真 DELETE + INSERT」：前者在 `recursive_triggers=OFF`
  （默认）下隐式 DELETE 不触发 AFTER DELETE 触发器 → FTS 虚表留旧词（实测复现）；后者 DELETE 必
  触发 `fts_ad`、INSERT 必触发 `fts_ai`，三方言安全，移除 footgun。
- mysql 高亮分支由「每命中、每字段一次 SELECT」改为**单次批量 `IN` 取回全部命中行原文**，再走
  现成的本地 `mark()` 截片段（sqlite/pg 本就引擎高亮/本地 `mark`，mysql 无内置 snippet）。消除大
  窗（如 limit=1000 → 千×字段数 次查询）塌方，且任意窗口高亮仍可用，不牺牲功能。

## v0.1.64

**feat（api.ts）：嵌套 handler 组**。default 导出里**非动词键 + 对象值**即嵌套 handler 组
——一个文件挂多个同动词端点不再必须拆子目录；同时**消灭静默丢弃**：声明了却注册不上的
导出键（非动词函数/数组/基元、动词键挂非函数）在启动/`oj build` 期可操作报错。

- 组名即路径段（与目录镜像同构），组可再嵌子组（上限 4 层）；组级 `.route` 作整组
  默认前缀，动词自身 `.route` 优先覆盖（绝对 `/` 开头挂 base 根下，否则相对本层前缀）。
- 判别红线：**先按键是否 verb 分派，再以 `typeof` 校验值**——动词键必须是函数
  （`.route`/`.schema` 等属性一律读作元数据，不拆子路由）；非动词键必须是普通对象。
  组对象的字符串 `.route` 是本层前缀声明（`route` 为保留键）。
- 组级 `.schema`（与组级 `.route` 同等地位）：组对象挂 `.schema` 作整组默认入参契约，
  组内动词无自身 `.schema` 时继承之，动词自身 `.schema` 在其上**合并**（同通道 `required`
  取并集、`properties` 动词逐键覆盖、其余通道级关键字动词优先）；合并发生在内省期，落到
  `RouteRow.schema`（`oj openapi` 与运行期守卫同源），非法契约 `server.schema_validation`
  装配期硬失败。`schema` 因此同列 `route` 为组级保留键。ambient 类型 `Object.schema` 同步放开
  （`global.d.ts`）。
- 防护：JS 内省 driver 内 `WeakSet` 路径环检测（`a.self=a` 内省期即失败，不拖死启动）
  + 深度上限 4；段名禁 `/` 与 `__proto__`/`constructor`/`prototype`，内省期权威校验、
  运行期 driver 与 `from_entries` 双保险（手改 `routes.js` 注入 → release 启动失败）。
- 派发：`Entry`/`Lookup::Hit`/`RouteRow` 携带点分 handler 链，`run_module` driver 逐段
  `Object.prototype.hasOwnProperty.call` + 计算式取值（连字符组名 `user-list` 可命中）；
  入参契约键同步改 (文件, 链)——嵌套组各 verb 契约互不串门。
- `routes.js` 为嵌套行写 `handler` 字段（顶层动词行不写，**旧产物无此字段照常启动**，
  以 `method` 兜底填链）；dev 内省与 `oj build` 共用同一递归 driver，双态零分歧。
- 行为变化：handler 缺失（含顶层方法未导出）由 405 改为 404「no handler」；「存在但
  非函数」仍为 405。
- 设计文档：`docs/superpowers/plans/2026-09-24-nested-handler-groups.md`（三方专家评审
  结论已并入 §八）。
- 示例与选型：`sample/src/nest/api.ts`（实体为根：`asset` 组含 `upload` 子资源、
  根级实体组 `.route`、连字符实体名；L1 用例 `sample/tests/nest.test.ts`）；
  「何时采用（拆目录 / 嵌套组 / 平铺三档取舍）」见 api-manual §4 与场景 31。

## v0.1.63（未打标签）

**feat（oj serve）：配置热更新（v1）**。`server.reload_api: true` 时 `oj serve` 走
「永生 listener + 外层单一 fallback」形态，支持零停机热更：

- `POST {base}/_system/config`（空 body）触发热更；`GET {base}/_system/config` 看当前代际
  （`config_path`/`sha256`/`loaded_at`/`generation`）；`GET {base}/_system/health` 看健康 +
  代际（旧 `{base}/health` 仍兼容但告警）。
- 热更流程：归一（load_cfg → fold_cli_mounts 重放 → 证书/公钥路径重放 → admission_gate）
  → 幂等判定（归一落盘文件 sha256 同代 → `unchanged`，不装配不 swap）→ 段 diff 三清单
  （`applied` 本代生效 / `restart_pending` 沿用旧池重启后生效 / `kept_listener` listener 级沿旧）
  → 影子装配（**复用首代连接池与插件 vtable**，不重建后端、迁移强制 verify-only、不重放 seed）
  → 任务池先建新池 fail-fast 再停旧池 → `watch` 通道整体 swap 内层 Router，旧代随在途请求自然 drain。
- 守卫：`auth:` 配置了 → 需 Bearer 验签（401）；未配 → 仅回环可调（非回环 403）。并发
  `POST` 拿不到串行锁 → 409 `reload in progress`。非空 body → 400。
- 失败不破坏在跑实例：装配失败返回 400 + 原因，旧代继续服务；新任务池建不起来则旧池仍跑。
- 证书 watcher 进程级单例：按「证书路径|公钥路径」去重，反复热更不再累积 watcher 线程 /
  inotify fd（spec §6 边界 5）。
- 设计文档：`docs/superpowers/specs/2026-10-12-config-hot-reload-design.md`（含 §3 外层
  fallback 分流、§5 全流程、§6 段 diff 矩阵、§9 边界清单，经双专家对抗复核 + 第二轮修订）。

## v0.1.62（未打标签）

**perf（bridge）**：请求热路径三项优化（基线与前后对比见 `docs/perf/baseline-2026-10-12.md`，
锚定快照 `docs/perf/data/2026-10-12.txt`）。

- **http 快照 memo**：`http.*` 属性访问此前每次全量深拷贝 RequestInfo（headers/query
  clone + 整个 body 重解析，实测 11.6µs/次）——现按请求代数命中 memo，每请求至多一次
  真快照（实测 −98%）。行为语义不变；`db.asTenant` 等请求中途改 `req` 的操作会失效
  memo（快照仍即时反映）。
- **模块执行 driver 常驻化**：每请求编译一次性 side-module driver → bootstrap 常驻
  `__ojRun`（AsyncFunction，`"use strict"` 前缀对齐 module 严格语义）。单次模块执行
  20.5µs → 4.23µs（−79%）；isolate module map 不再随请求数无界增长。错误信封保持
  `类名: 消息` 形态（`NotCapable: …` 等）。
- **release 模式免每请求 stat/canonicalize**：driver spec 每路径首请求冻结（dev 热重载
  语义不变；release 下改文件本就须重跑 `oj build`）。

**perf（serve）**：请求路径去重复功——鉴权头 map 单次构造（此前开 auth 时字符串化两遍）；
静态资产 ETag(mtime-len) + `If-None-Match` → **304**（免读盘免传输；HTML 走 meta 注入
不参与，缓存策略归 `server.html_cache_control`）；`html_meta` JSON 进程缓存 + 异步读
（此前每 HTML 请求在 async worker 线程同步读盘）；无注入页面零拷贝。

**perf（tasks）**：worker 对齐循环免每 5ms 每任务全量 TaskEntry clone；事件日志内存计数
替代逐条 stat、BufWriter 自然刷盘替代逐条 flush。

**chore（ci）**：release 流水线 publish-npm 等待 package 成功（根除首发 run 空 dist 竞态）。

**chore（bench）**：新增 `js/run_module`、`js/http.access` 基准补真实路径盲区；
`scripts/perf-baseline.sh` 导出中位数快照供跨版本对比。

本版无新增 JS API / 报错文案 / 限制变化——`docs/devkit/` 四件无需对齐（http memo、
log 级别短路、ETag 对 JS 面透明）。

## v0.1.61

**feat（db）**：JS `db.dialect()` 报连接引擎名（`"sqlite" | "mysql" | "postgres"`）。供
`_shared` 共享模块与诊断分派方言 SQL；`db.tx` 回调对象同面（并带 `isTx: true` 标记事务域
句柄——DDL 必须拒绝在此类句柄上执行，见 search）。业务 handler 分支方言 = 放弃跨引擎
可移植承诺，慎用。

**feat（versions）**：内容版本化原语 `sample/src/_platform/_shared/versions.ts`——CAS
内容表（sha256 去重，CHAR(64) PK）+ 修订表（`UNIQUE(entity_type, entity_id, version)`
乐观锁兜底）+ 行级 LCS diff（格子预算 4M 闸）。`commit/get/history/diff/rollback`；
并发双 commit 与 `expect` 撞版本统一 409 `version conflict`；在调用方 `db.tx` 内调用即
同事务。建表迁移 `_platform/migrations/0002__versions.{sql,mysql.sql,pg.sql}`（MySQL
TEXT 不可作 PK，故走手写方言迁移而非 schema.yaml）。

**feat（search）**：引擎原生 FTS 统一面 `sample/src/_platform/_shared/search.ts`——
sqlite FTS5(trigram) / mysql FULLTEXT(ngram，≥5.7.6) / postgres tsvector+GIN(PG12+)。
`ensureIndex`（DDL，进程内每表一次，**禁止入 db.tx**——`tx.isTx` 直接拒绝）/
`index`/`remove`（业务表 upsert/delete，绝不直写 FTS 对象）/`query`（绑定参数 + 标识符
白名单 + 高亮：sqlite `snippet()`、pg `ts_headline()`、mysql 应用层截窗）。sqlite 短词
（<3 字符）自动回退业务表 LIKE；FTS 短语引号包裹防语法注入；pg 占位符 `$n`。

**feat（sso）**：HTTP 表单 / CAS SSO 登录来源。config 顶层 `http_sso:` 段（map，键 =
提供者名）+ JS 全局 `sso.providers`（段缺省报 `http sso not configured`，同 oidc 语义）；
装配期校验（kind 白名单 / form 必 `success_when` / cas2 必两 URL / 名字禁 `:` / 非 https
缺省拒绝、`allow_http: true` 显式放行）。参考实现 `sample/src/sso/`：form 转发凭据
（`body_encoding: form|json`，判定 `success_when` 点路径，网络错 502 / 判定失败 401 分态）
与 cas2 302+ticket（XML 命名空间容忍正则）；JIT 键 `sso:<provider>:<tenant>:<username>` +
`"!sso"` 占位 hash（该号永不可密码登录）；CAS 交接红线：token 不进 URL（httpOnly 双
cookie）、302 目标白名单（`/` 开头非 `//`）。登录端点与 302 腿都进 `auth.` / `tenant.`
两条匿名列表。`HttpSsoProvider` 手写 `Default`（derive 会绕过 serde 缺省函数，Rust 侧
直接构造会得到空字段名的坏配置）。

**docs（devkit）**：四件同步——api-manual（`db.dialect` / `sso.providers` 全局、第 10 章
「sso」配置段、排障表 7 行、v0.2 限制表 FTS 边界）、scenarios 场景 28 重写（分层事实 +
JIT 占位 hash + CAS 交接红线）与新增场景 29/30、SKILL 路由与陷阱行、README 索引。

**test（sso）**：独立 e2e 目标 `oj/tests/sso_e2e.rs`（隔离 oj-auth OnceLock）：form
JIT 登录 + cas2 ticket 回校 + provider 未配置 400 + 坏票 401（mock 上游为项目内业务模块）。

**test（L1）**：`sample/tests/{versions,search}.test.ts`——versions 四用例（提交/取回/
diff/回滚、乐观锁 409、CAS 去重、事务回滚一致性、大文档闸）；search 三用例（增删改检索
一致、短词回退、DDL 拒事务、标识符白名单）。

## v0.1.60（未打标签）

**feat（exec）**：`oj exec` 子命令不再要求 `config.yaml`（未找到时静默回落内置默认，不再向
stderr 打 `note: no config.yaml found …`；与 `oj info` 同口径，仅 `serve`/`migrate`/`openapi`
等依赖后端配置的场景保留该提示）。同时 `oj exec -e '<expr>'` 与 REPL 默认回显单表达式的求值
结果（devtools 风格）：仅当整段是单个顶层表达式语句时才包裹 `console.log((<expr>));` 输出其值
（如 `oj exec -e '1'` 输出 `1`、`oj exec -e '({a:1})'` 输出 `{"a":1}`）；多语句 / 声明 / 已显式
`console.log` 等场景不回显，避免污染输出。

**chore（ci/npm）**：npm 发布鉴权切到 **Trusted Publishing（OIDC）**。npmjs 账号启用
Two-Factor Authentication 后，CI 的非交互发布只剩两条路——勾了 Bypass 2FA 的 granular
token（长期凭证，要轮换；包级若设「disallow tokens」直接不可用）或 OIDC；本仓选后者：
`publish-npm` job 加 `permissions: id-token: write` 并把 setup-node 提到 Node 24
（npm ≥ 11.5.1），由 npm CLI 用 GitHub Actions 的 OIDC id-token 现换短时发布凭证，
仓库不再存 `NPM_TOKEN`（该 secret 已可删）；`npm whoami` 步骤随之删除——OIDC 下没有长期
身份可问，官方亦明确它不校验 trusted publishing 权限。`scripts/npm-publish.sh` 新增
**§1b 预检**（先于一切装配动作）：npm CLI < 11.5.1 即 fail、无 GitHub OIDC 环境变量即
fail、检测到 `NODE_AUTH_TOKEN` 即 fail（npm 会在 OIDC 失败时静默回退到 token，配错就
永远暴露不了）。配套：包元数据 `repository`/`homepage` 随 GitHub 仓库更名订正为
`everpan/oj-bin`（官方强校验 `repository.url` 须与发布仓库完全一致，不一致则 publish
失败）；`npm-publish.test.sh` 自检补到 7 例（新增三项门禁 + npm 版本边界 11.5.1 放行）。

**fix（ci/smoke）**：`smoke-npm` 装包前先用 `npm view` 等 registry 可见（主包 + 本 triple
子包，每包最多 10×20s），再 `npm i`（retry 3×30s）。原实现只有 install 的 3×20s retry：
v0.1.59 发布时 Windows 腿连吃三个 `ETARGET`（主包 15:54:16Z 才落 registry，Windows 腿
15:54:03Z 就开装，命中尚未同步的 CDN 节点）——这是「本 runner 视角还没这版」，不是包没
发出去；现在先等可见再装，并把两种失败（等不到可见 vs 已可见却装不上）的报错分开。

**一次性手工前置**（只有人能在 npmjs.com 做）：为 `@oj-bin/oj` 与三个
`@oj-bin/oj-<triple>` **各配一遍** trusted publisher（per-package）——GitHub Actions /
`everpan/oj-bin` / workflow `release.yml` / 允许 `npm publish`；配置保存后 npm 不校验，
且**须在 2 天内完成首次成功发布**，否则配置失效需删了重建。详见
`docs/superpowers/specs/2026-09-11-npm-publish-design.md` §7。

## v0.1.59（未打标签）

**fix（cli）**：`oj exec` / `test` / `migrate` / `schema diff` / `openapi` 缺省目录探测
（无 `-d`、无 api 挂载时向上搜 src/dist）只认「像业务树」的候选——首层 `*/manifest.yaml`、
`manifests.yaml`（release 锁）或空树；源码仓自己的 `src/`（首层子目录无 manifest）被跳过，
裸 `oj exec` 不再在源码仓根爆 `module 'bridge' missing manifest.yaml`；全程无合格候选 →
回落 `.oj-no-api` 占位目录（必然不存在，模块扫描 = 零模块）并打 note 指路 `-d`/`-c`——
exec（纯脚本不需要表白名单）照常跑，test/migrate/schema diff 由各自的目录存在性检查给出
明确报错。**`oj exec` 不需要 config.yaml**（v0.1.57 起 `-c` 可省，纯计算脚本零配置可跑）。
文档同步：exec 章明确该契约，user-manual §3.1 增补完整「改前 → 改后」迁移示例。

**chore（plugins）**：移除 `oj info` / `ojInfo()` / `GET {base}/plugins` / JS `plugins()`
输出里恒空的 `unknown_axes` 字段（v0.1.54 引入的「宿主升级窗口信号」零下游消费——泛型轴
通道承接一切合法新轴，typed 未知名在装配期 stderr 告警后忽略，告警保留）。插件自省面
键集收敛为六键：`{name, semver, abi_version, fingerprint, description, host_abi_version}`。

## v0.1.58

**breaking（config/serve）**：站点配置删除旧键，升级为顶层 `mounts:` 扁平挂载表——
一行 = 一个 URL 前缀 + 一个目录（api/web 恰好其一），支持多 API 目录与多静态站点。

- **五个旧键删除**：`server.api_prefix`（含旧键名 `base`）/ `server.app_path` /
  `server.app_prefix` / `server.static_sites` / `server.app_spa_fallback`。config 里
  出现任一个 → **启动报错并输出迁移后的 `mounts:` YAML**（按「旧写法 → 新写法」逐键
  两列，`app_spa_fallback: true` 加到每一个 web 条目——旧版它是全局开关；绝不静默迁移）。
  迁移对照见 `docs/user-manual.md` §3.1。
- **`mounts:` 语义**：按前缀**最长命中、跨挂载不回落**；同前缀一条 api + 一条 web 可配对
  （api 优先，配对 web 无 SPA 回落），同类重复报错；值空串报错；`spa: true` 要求同前缀
  无 api 挂载；允许根 `/`；web 挂载仅 GET/HEAD（**其余方法由旧版「落入 404」改为显式
  405**）。目录 canonicalize 逐条目 fail-fast（api 挂载目录缺失不再静默空路由）。
- **内建端点零 URL 变化**：`/health`、`/plugins`、`/blob/{key}` 依旧注册在 api 挂载前缀
  下（今日即 `{base}/...`，base 默认 `/v1/api`），逐 api 挂载各注册一份。
- **SPA 回落改 per-挂载显式 `spa: true`**（默认 false）——继承 v0.1.20「静默把 404 变
  200 会掩盖错配」的立论；`path_under_base` 排除检查结构性消亡（api 前缀路径恒最长命中
  api 挂载）。
- **CLI**：`--api-path d [-b B]` → upsert `{prefix: B, api: d}`（B = `-b` > 默认
  `/v1/api`；**裸 `-b`（无 `--api-path`）报错**——挂载自带 prefix，无处附着）；`--app-path`
  裸 `d` → upsert `{prefix: "/", web: d}`、`prefix=dir` → upsert 同前缀 web 条目（保留
  headers/spa）。`oj test` / `test fixture` / `migrate` / `exec` / `openapi` 新增
  `--site <prefix>`：选 api 挂载（只用该树与其前缀）；命中 web 挂载报错并列出全部 api
  prefix；与 `-d`/`-b` 互斥。
- **装配**：多 api 树并集装配——迁移/seed/fixtures/schema 收敛逐 api 树执行；表名跨树
  重复沿用 S002 fail-fast；**模块名跨树重复改报错**（旧 `module_map.insert` 静默共存）；
  路由表逐挂载构建，`html_meta_handler` 按前缀定表，`GET {base}/plugins` 数据不变。

**feat(sample)**：`sample/config.yaml` 改写为 `mounts:` 形态（api `/v1/api` + web `/`
指 `dist`，URL 不变）；`sample/README.md` 命令与说明同步。

**docs**：`docs/user-manual.md` §3 重写挂载章 + §3.1 迁移小节；devkit 四件同步
（api-manual「mounts（v0.1.58）」节 + 错误/限制表、SKILL 陷阱速查、scenarios 场景 2、
README 版本行）。

## v0.1.57（未打标签）

**feat(cli)**：所有子命令的 `-c/--config` 改为可选，并统一配置搜索路径。

- 搜索顺序（省略 `-c` 时）：① CWD 逐级向上找 `config.yaml`（项目根或任意上级目录有一份
  即可）；② `$HOME/.oj/config.yaml`（Windows 回落 `USERPROFILE`，用户级兜底）。两处都没找到
  → 不报错，用内置默认 Config 继续（stderr 打 `note: no config.yaml found …`；config_dir
  回落 CWD，相对路径语义不变）。显式 `-c` 指向缺失文件仍 fail-fast。
- 无需配置即可运行：`oj build` / `oj openapi` / `oj exec`（纯计算脚本）/ `oj info` /
  纯静态 `oj serve`（`--api-path` + `--app-path` + 证书旗标俱足时）。需要后端的命令
  （`migrate` / `test` / `schema diff` / `fixture` 等）在用到后端时给出「未声明 default 库」
  类错误，不再先报「config 文件不存在」。
- `oj secret seal/open` 的 `-c` 缺省同样走统一搜索；`open` 私钥仍优先
  `OJ_SECRET_KEY` / `OJ_SECRET_KEY_FILE` 环境通道。
- `oj openapi` 漂移提示的 regen 命令不再强带 `-c`（未给定时）。

## v0.1.56（未打标签）

**fix（plugins）**：打包形态（deploy.sh / npm 启动器，glibc 发行包经 ld-linux 启动）插件发现与
daemon re-exec 不再依赖 `current_exe`。

- 插件发现新增**打包布局候选**：`OJ_BUNDLED_LD` 上溯两级得 `<bin>/plugins`，置于 exe 启发式
  之前；优先级 env > toml > 打包布局 > exe > workspace_root 不变，非打包形态行为不变。修复
  npm 发行包（0.1.55 实测，`ojm dev` 必现）零插件加载——插件文件齐全也报 fail fast
  「no auth plugin loaded」。
- `oj serve --daemon` 打包形态 re-exec 目标由 ld.so 改为 `<bin>/oj` 启动器（自带
  `OJ_BUNDLED_LD`/`LIB` 导出与 ld 链），不再把加载器当 ELF 加载导致秒退。

## v0.1.55

**fix（fs）**：Windows 下 jail 内 symlink 逃逸被放行（CI 缺陷钉 `fs_symlink_escape_denied` 暴露）。

- **根因**：相对路径此前在 JS 门面用 `root + "/" + p` 拼接——Windows 上 root 已
  canonicalize 成 verbatim 形式（`\\?\C:\...`），`\\?\` 前缀关闭分隔符归一，`/` 不再是
  分隔符，canonicalize 必然失败 → 回退路径只 canonicalize 了父目录（root 本身）再拼回
  叶名，**叶级 symlink 从未被解析**，root 内指向 root 外的 symlink 读取被放行。unix 拼
  接结果干净、canonicalize 直接成功并跟随 symlink，故仅 Windows 受影响。
- **修复**：相对→绝对的折叠移进门面 op `op_fs_resolve`（Rust `Path` 语义，跨平台正确；
  `..`/`.` 先对 root lexical 折平再 canonicalize，Windows verbatim 路径不归一 `..` 的
  问题一并消除）。JS 门面 `fs.*` 退化为透传；内部 op `op_fs_root` 随之下线。对外语义与
  错误文案不变（相对路径解析到 jail 根之下、越界 `NotCapable`）。

**fix（tasks）**：panic 补员与停机并发的 join 竞态（CI 缺陷钉
`given_worker_panic_when_respawn_then_live_recovered` 暴露）。

- 补员由垂死 Worker 线程内递归 `spawn_worker` 完成，替补句柄的 push 发生在 `spawn()`
  返回之后；`shutdown_and_join` 单次 `mem::take` 可能抢在 push 之前拿走句柄表 → 替补
  Worker 漏 join，`live` 停在 1（停机收场不等待仍在跑的 Worker）。现循环 take+join 至
  `live == 0`——stopping 置位后补员有界，必然收敛。

**feat（exec）**：`oj exec` 输出通道分离（管道友好）+ 裸 `oj exec` 缺省进 REPL。

- **输出通道分离**：`console.log`/`console.info` **原样**输出 stdout——不再带 `INFO`
  级别前缀（此前 `INFO   hello` 形态污染管道消费方），msg 内换行原样保留；
  `console.debug`/`console.warn`/`console.error` 与 `log.*`（zap 结构化日志，**含 info
  级**）一律走 **stderr** 并保留 `{LEVEL:<5}  ` 级别标签——诊断走日志通道（Unix 约定），
  不混进管道结果。`--log-file` JSONL 语义不变：全部级别照旧带级别标签落盘。实现上
  JS 侧 `log.*` 改走新增的显式 op `op_exec_log_err`（与 console 通道分离，不用 level
  魔数位编码）。
- **裸 `oj exec` 缺省进 REPL**：无 `<file>` / `-e` / `--repl` 时不再报错
  「需提供 <file> / --code / --repl 之一」，缺省进入交互式 REPL（真终端 rustyline，
  管道/重定向输入走普通回放）；`--repl` 与其他入口的互斥报错保持不变。

## v0.1.54（未打标签）

**feat（插件体系）**：插件轴清单自报 + 泛型轴通道（新轴零宿主改动）+ 插件自报配置键 + `oj info` CLI / JS `ojInfo()`。

### 插件作者向

- **轴清单自报（`oj_plugin_axes()`）**：入口宏 `oj_plugin_entry!` 现在双发——除既有的
  per-axis `oj_plugin_axis_<name>` 符号外，新增 `oj_plugin_axes()` 返回
  `RVec<AxisDecl>`（轴名 + kind + vtable）。宿主探测**自报清单优先**，清单缺失才回落
  逐轴 dlsym（打 deprecated 告警）。**旧插件（无新符号）无需重编即可继续加载**；
  但重编后须与宿主同批发布（`cargo xtask build` 联编），别混跑版本。
- **泛型轴通道**：宏新增显式泛型臂 `generic(name) => &VT`（`AxisDecl.kind=GENERIC`）。
  泛型轴**不占类型化轴槽、不加 `TYPED_AXES`、零 ABI 变更**——新后端轴（如 cache、
  queue）从此不需要宿主发版。JS 调用面：`axis(name).op(...args)`（args 经 BigInt-safe
  `ojStringify` 序列化，末位可挂 opts 对象）。**泛型轴名避开 9 个保留名**
  （es/db/blob/bus/kv/auth/mq/mail/ldap）——旧宿主（无 kind 概念的 pre-kind 宿主）按名
  cast，撞名会把 `GenericVtable` 误当类型化 vtable。
- **插件自报配置键**：宏 `config: "key"` 声明后，宿主 cfg 解析增加第 2 级——
  `plugins:<name>` 非空透传 → 顶层 `<key>` 段（全量 Value，段可选，未配置给 `{}`）→
  按名遗留臂。未被子报 key 或透传消费的未知顶层段，启动时打 `unconsumed config
  sections` 诊断（拼写错误 / 插件没装的早期信号），并可在 `oj info` / `ojInfo()` 里查。
- **开发模板**：新轴范式见 `tools/plugin-template`（命名三方对齐：crate 带 `oj-` 前缀、
  descriptor 名剥离；`config:` 声明；xtask 联编与独立 cargo 两路径构建；desc 里注明
  宿主最低版本）。

### 运维向

- **`oj info [-c config.yaml]`** CLI：phpinfo 风格诊断，五段纯文本——build（oj 版本 /
  profile / host triple / V8 / exe / config 路径）、abi（ABI_VERSION + 宿主指纹）、
  plugins（每个插件 name/semver/abi/desc + `unknown_axes`）、backends（声明面：db
  schemes、blob 有无、broker kinds、kv/auth/es/mail/ldap/mq 槽位）、config（段名清单 +
  unconsumed 段）。**只报声明面**：不 connect 库/broker，config 只出键名不出值。
- **JS `ojInfo()`**：与 CLI 同一装配体（`assemble_ojinfo` 单一事实源），handler 进程内
  自省；**无公共 HTTP 端点**（需要时自己包业务路由透出）。config 段同样只出键名。
- **oj-ldap 迁移泛型轴**（双轨期）：JS 调用面改为 `axis("ldap").bind/search/searchPaged/
  whoami/compare`（op 集与语义不变，实例选单经末位 opts 的 `key`，缺省 `default`）。
  宿主类型化 `ldap`/`LDAP` 全局保留，但装配迁移版插件后调用报
  `ldap not configured`（旧版 typed 插件仍可加载，二者择一）。
- 同名泛型轴多插件提供 → 装配期 fail-fast（泛型轴每名单提供者）。

**fix（npm 分发）**：主包 `@oj-bin/oj` 此前只靠 `postinstall` 把二进制落盘到
`<项目根>/bin/`，**未声明 `bin` 字段**，导致 `pnpm dlx @oj-bin/oj` / `npx @oj-bin/oj`
报 `ERR_PNPM_DLX_NO_BIN`（找不到可执行入口）。

- 新增 `npm/oj/bin.js` 启动器（零依赖 CommonJS）：与 `postinstall.js` 共用同一份
  `platform-arch → triple` 反向表，经 `require.resolve('@oj-bin/oj-<triple>/package.json')`
  定位平台子包后 exec 其 `oj`/`oj.exe` 二进制，转发 argv 并传播退出码；子包不可达
  （如 `--omit=optional`）时回退到与 postinstall 相同的「平台子包未找到」提示并退出 1。
- 主包 `package.json` 模板新增 `"bin": { "oj": "bin.js" }` 并把它列入 `files`；
  `scripts/npm-publish.sh` 主包装配步骤同步拷入 `bin.js`。
- 文档对齐：`npm/README.md`、`docs/ops-manual.md` §1.1、`docs/devkit/README.md`、
  `docs/devkit/api-manual.md` 安装小节补 `pnpm dlx @oj-bin/oj` / `npx @oj-bin/oj`
  一次性运行说明；设计 spec `2026-09-11-npm-publish-design.md` §2.3 补 `bin` 字段与
  dlx 行为，§3 已知缺口补 dlx 兜底路径。回归测试 `npm/oj/test/bin.test.js`（argv 转发 /
  退出码传播 / 缺子包）全绿。

## v0.1.53 —— JS handler 本地文件读写（`fs` 全局）（未打标签）

**feat**：移植 Deno 官方 `deno_fs` 扩展（版本锁对齐 deno_core 0.411；`deno_io`
一并注册供其 read/write 原语），为 JS/TS handler 提供本地文件系统能力：

- 新增 `fs` 全局（9 个一次性 async API）：`readFile` / `readTextFile` /
  `writeFile` / `writeTextFile` / `mkdir` / `remove` / `rename` / `stat` /
  `readDir`。**不暴露 fd 句柄**（op 内自开自关，池化 runtime 无跨请求 fd
  泄漏面）；大文件请走 `blob`。
- config 新增 `fs:` 段：`root`（jail 根，相对 config 目录解析，缺省 `data`；
  不存在/非目录启动 fail-fast）+ `readonly`（写 API 全拒）。**段缺省 = 不启用**
  （fail-closed：`fs.*` 抛 `NotCapable`）。
- 安全模型双层：门面层 `op_fs_resolve` best-effort canonicalize + root 前缀
  裁决（封 `..`/绝对越界/symlink 逃逸）；deno_permissions 容器 read/write
  轴收窄到 root、其余轴（net 等）放行不影响 fetch/WS 出站。
- 相对路径解析到 jail 根（deno 原生语义是进程 cwd，门面层改写）；
  挂载 `TextEncoder` / `TextDecoder` 全局（30_fs.js 文本助手依赖）。
- dev / release / `oj test` 三路径一致可用；`oj build` 零处理。

文档：`docs/plugins/fs.md`（归属索引，核心内置非插件）；devkit 四件对齐
（api-manual §6 `fs` 章节 + §7 错误表 + §10 配置表 + 总表 25 组；SKILL.md
陷阱 4 条；scenarios.md 场景 26；`sample/global.d.ts` 增 `FsApi` 类型）。
测试：单元 7（往返/逃逸/readonly/symlink/池复用/授权构造）+ e2e 2
（读写回环、readonly 写拒绝）。

## v0.1.52 —— 全库评审修复（鉴权 / panic 恢复 / 资源健壮性）（未打标签）

**动机**：四路架构评审（核心运行时 / CLI+HTTP / 插件体系 / 文档）产出的 P1/P2 问题
批量修复，每个修复带防护测试；同时补全 `docs/user-manual.md` §3 配置参考缺口并做
全库文档对齐。本版**无新 API**，devkit 四件按行为变更逐条对齐（见各条 v0.1.52 标注）。

**fix（鉴权）**
- 任务控制面 PATCH/DELETE 守卫动词失真：`admitted` 硬编码传 `"GET"` → 传真实
  method。此前按方法区分权限的 oj-auth 守卫会被只读凭据绕过或误拒。
- 任务日志先截断后过滤：busy 任务刷屏时 quiet 任务查日志恒 0 条 → 改为全窗过滤后截断。

**fix（panic 恢复与停机）**
- WS worker 帧中 panic 后同连接排队帧永久挂起：恢复路径新增 `Scheduler::panic_conn`
  （复用 drop_conn 作废排队帧 + 清 in_flight），后续帧收到错误而非无限等待。
- task worker panic 不补员：对照 frame_pool 补齐 respawn（停机中不补）——long 任务
  不再随一次 worker panic 静默死亡到重启。
- `run_once` 无视停机：`stopping` 置位后拒绝新的一次性任务（明确 Err），排空循环
  丢弃待执行项——长 cron 脚本不再无限期阻塞 shutdown；在途作业走既有 grace 看门狗。
- ws-retire 线程堆积：空池 detach 用 `retiring` 标志去重，高抖动 + 长 linger 下
  不再每次叠一个 sleep 线程。

**fix（资源与健壮性）**
- `await_ffi` 忙旋：前 64 次 poll `yield_now` 快路径，之后 500µs 退避——db/es/blob/kv/bus
  慢调用不再单核空转（mail/mq 的 sleep 版语义不变）。
- `DELIVER_TARGETS` 锁毒化自愈：`unwrap_or_else(into_inner)`，一次毒化不再连锁
  panic 插件线程。
- HTTP 状态对超大 `code` clamp（此前 `as u16` 按位回绕成错值）；信封 body 保留全精度。
- SQL 守卫 `sql_memo` 缓存加 4096 上界（超界清空，正确性无损）。
- `ws.broadcast` 支持二进制（ArrayBuffer/Uint8Array → 新 op `op_ws_broadcast_bin`），
  与 `ws.send` 对称；非法入参报错而非发 `"[object Object]"` 帧。
- `db.tx` rollback 本身失败不再吞业务异常（始终抛 handler 原始错误）。

**fix（CLI）**
- `oj test` 递归扫描 `tests/` 子目录（`_` 前缀目录跳过）——此前子目录 `*.test.ts`
  静默忽略。
- fixtures 幂等门禁：非幂等 INSERT（判据同 S006）在 `oj test fixture` 灌入前报错；
  此前注释声称「幂等可重复灌」但无检查强制。
- `oj openapi` dev 分支内省失败对齐 release 语义 fail-fast——`--check` 不再被
  静默缺路由误报漂移。
- cron 到点重读注册表：PATCH 改表达式/停用不再被入睡前的旧快照覆盖一次；
  任务 probe 失败打 warn 点名任务与原因（行为不变仍退避重启）；
  任务目录扫描跳过符号链接（自引用符号链接死递归防护）。
- ldap 双源错误文案续行修复（不再夹长串空格）；xtask `find_crate_dir` 排序取
  首个命中（结果确定性）。

**fix（插件）**
- **oj-db-postgres：typed 流式路径静默 null → 响亮报错**（`undecodable_column`，
  含列名+类型+cast 线索），对齐 mysql「绝不静默 null」纪律；流式遇错 yield Err 终止。
- oj-db-mysql / oj-db-postgres：dialect 未知/closed handle 上送 `"unknown"` + 告警，
  不再冒充 `"sqlite"` 误导宿主方言选择。
- oj-blob-s3：`upload_url` 信封改 serde_json 构造——URL 含非 ASCII 时不再产出
  `\u{…}` 非法 JSON。
- oj-es：reqwest `connect_timeout(5s)` + `timeout(30s)`——ES 黑洞不再永久悬挂
  插件任务与 socket。
- oj-auth：二次 init 换 cfg 时经 host.log 打 warn（沿用首份），不再静默忽略。
- 8 个插件的 tokio runtime 统一 `.worker_threads(2)`（16 核机常驻线程 ~130 → ~20）。

**docs**
- `user-manual.md` §3 配置参考补全：`auth` / `cors` / `secrets` / `vars` / `db_query`
  / `static_sites` 六段 + `server` 块 v0.1.27/30 项（多站点、上传上限、SPA 回落、
  html meta、`response_headers`、`route_timeouts`）。
- 全库文档对齐：`server/` → `serve/` 改名（2026-10）、ABI_VERSION 11、AXES +ldap、
  CLI 子命令全集（exec/migrate/schema diff/secret/openapi）、S001–S008 检查编号、
  全局对象表补 mail/ldap/tasks/vars/Kafka/RabbitMQ；devkit 四件同步（broadcast 二进制、
  oj test 递归、fixtures 门禁、openapi fail-fast、tx rollback 语义、code clamp）。

## v0.1.51 —— SQL 执行追踪（dev 日志 + 运行时画像）（未打标签）

**动机**：开发与排障时看不到 SQL 到底跑了什么、跑了多久。补一层**单一内部 recorder**：
所有 SQL（池路径 `db.query/exec/stream` 与事务路径 `tx.query/exec`、`db.nextSeq`）都在
op 层计时并产出事件，同时喂给两个出口——dev 结构化日志与每请求运行时画像。

- **dev 日志（默认开）**：每条 SQL 打 `target="oj::sql"` 的结构化日志，含 `sql` / `db` /
  `ms` / `rows` / `tx`（是否事务）/ `src`（模块名）/ `status` / `err`。release 默认关，
  可由 `db_trace.enabled: true` 强制开。
- **`db.sqlProfile()`（新增 JS 原语）**：返回本请求画像快照
  `{ count, totalMs, slow:[{sql,ms,db}], byDb:{db:{count,ms}}, events:[{sql,params,db,inTx,source,ms,rows,ok,error}] }`，
  handler 想看时自己调（性能汇总、慢查询速览、逐条回放）。
- **dev 信封 `_sql`**：dev 追踪开启且本请求有 SQL 事件时，`json.ok/fail` 的信封追加兄弟字段
  `_sql`（画像快照），裸 `curl` 即可见，生产追踪关闭则信封不变。
- **参数默认脱敏**（`db_trace.redact_params: true`）：只记「参数个数」，**绝不**把密码/手机号
  打进日志或画像；本地排障可设 `false` 显式打开明文（值经 JSON 序列化）。
- **慢查询阈值**（`db_trace.slow_ms`，默认 0 = 全记）：仅过滤 dev 日志与画像里的 `slow` 列表；
  画像 `events` 始终记全量。
- **配置段 `db_trace`**（顶层，不能塞进 `db:` —— `db` 是 name→DSN 的 map）：
  `enabled`（缺省 = dev 自动开 / release 自动关，可强制）、`redact_params`、`slow_ms`、`to_log`。
- **零开销默认**：release 或 `enabled:false` 时 recorder 直接返回，不计时、不分配、不写日志。
  现有 `Bridge` 直接构造（测试/exec）默认关闭追踪，不受影响。

### fix

- **`oj --help` / 子命令 `--help` 说明过长导致换行错乱**：`oj/src/args.rs` 里 clap 实际渲染的
  帮助文本普遍偏长（单条说明多行、资源 profile 旗标 `--redis/--blob/--es/--broker/--kafka/
  --rabbit` 12 处重复长句），在窄终端下缠绕、版式混乱。统一精简为单行或极短两行：
  serve 的 `--api-path/--app-path/--console-log/--daemon`、migrate/test/schema diff/exec 的
  `--dir/--db`、`test`/`exec` 子命令简介，以及 12 个资源 profile 旗标（表述压成
  `<源> profile（config.<段>；缺省 default；未声明 fail-fast）`）。仅注释文本变更，无功能/行为变化。

## v0.1.50 —— `oj exec` 内联代码与交互式 REPL（未打标签）

**动机**：`oj exec` 原先只能执行磁盘上的 `.ts`/`.js` 文件，临时调试、一次性求值、管道/CI
里嵌一小段代码都得先落盘。补齐两类轻量入口：**内联代码**（`-e/--code`）与**交互式
REPL**（`--repl`），三者与 `file` 互斥、必选其一。

- **`-e, --code <code>`（内联代码）**：直接执行字符串里的 TypeScript（JS 子集亦合法），
  不落盘。后端全局注入、`--db/--redis/.../--log-file`/`-- arg...` 等旗标与文件模式完全一致；
  代码以 `file:///oj-eval.ts` 合成 specifier 走 side-module（TLA 保真），**不能含相对
  import**（无基准目录，内联代码应自包含）。
- **`--repl`（交互式 REPL）**：逐行读 stdin，每行以 TS 转译后独立求值，同一 isolate 内
  后端全局（`db`/`kv`/`blob`/`console`/`log`/...）全部可用；Ctrl-D / Ctrl-C 退出，退出码 0。
  每行是一个独立模块、顶层绑定作用域隔离，**跨行共享状态需显式挂到 `globalThis`**
  （如 `globalThis.x = 1`）；与内联代码同理，REPL 行内不支持相对 import。真终端下由
  **rustyline** 接管原始终端（方向键 / 行内编辑 / ↑↓ 翻历史），不再把 `\x1b[A` 等转义
  序列原样回显成乱串；管道 / 重定向输入（CI、测试、文件回放）走普通 BufRead。
- **互斥与校验**：`file` / `--code` / `--repl` 归到同一 `ArgGroup`（`multiple = false`）——
  两两组合（如 `file + --code`、`file + --repl`）由 clap 报错；三者皆无则由 `run()` 报
  `exec: 需提供 <file> / --code / --repl 之一`。
- 装配/迁移门禁/扩展顺序与既有 `oj exec` 文件模式完全同源（`build_runtime` 抽出共用，
  `boot_if_set` 补跑 ext_boot）；退出码语义不变（settle 0 / 异常·加载失败 1）。
- **全仓重命名 `server/` → `serve/`**（crate 名与目录名同步，`server_cmd.rs` →
  `serve_cmd.rs`、`ServerArgs` → `ServeArgs`；config 键 `server:` 不变）。开发者影响：
  `cargo test -p server` → `-p serve`；对外行为与产物布局不变。

## v0.1.49 —— fixture 归入 test 子命令（未打标签）

**动机**：`fixture` 仅为测试服务的演示数据灌入，原作为顶层子命令与 `test` 平级，语义上
属于测试范畴。把它收进 `oj test` 之下，CLI 层次更贴合「测试相关动作都在 `oj test` 之下」。

- **`oj fixture` → `oj test fixture`**：`fixture` 由顶层子命令改为 `test` 的子命令，
  用法与旗标完全保留（`-c/--config`、`-d/--dir`、`--db`、`[module]` 位置参数不变）；
  `oj test`（不带子命令）行为不变，仍跑 `*.test.ts`。
- 旧的顶层 `oj fixture` 已移除，调用会报 `unrecognized subcommand 'fixture'`。
- 装配路径不变：`oj test fixture` 仍走 `migrate_cmd::run_fixture` 的**瘦身装配**
  （config → 插件 → 开库，无证书门禁），与 `oj migrate` / `oj schema diff` 同源。
- 文档同步：`docs/cli2.md`、`docs/user-manual.md`、`docs/migration.md`、
  `docs/modules/04-oj-cli.md`、`docs/modules/02-config.md`、`docs/modules/07-data-layer.md`、
  `docs/db-guide.md`、`docs/devkit/api-manual.md`、`sample/README.md` 及源码注释中的
  `oj fixture` 引用全部更新为 `oj test fixture`。

## v0.1.48 —— 测试稳定：`oj openapi` 用例临时目录不再互踩（无功能/行为变更）

- **临时目录不再互踩**（v0.1.47 后修复，纯测试基建，无用户可见变更）：
  `oj/src/openapi_cmd.rs` 的 `synthetic_table` / `table_with_contract` 与两处独立用例都按
  **进程 pid** 拼临时目录（`oj-oa-syn-<pid>` 等），同进程内并行跑时一方的
  `remove_dir_all` 会打断另一方的 `create_dir_all` —— 表现为
  `check_detects_no_drift_and_drift` 偶发 panic（单跑必过、全量跑时随机红）。改为
  `unique_tmp(prefix)`（pid + 原子序号，每调用一个目录），并补防回归用例
  `synthetic_tables_use_distinct_temp_dirs`。

## v0.1.47 —— blob 服务端搬运与区间读：`blob.copy` / `blob.move` / `blob.readRange`（ABI 11）

**动机**：大文件（v0.1.38 起流式直落 blob）在 **JS 侧收尾**时代价全在桥上——把临时对象
「转正」要 `blob.get` + `blob.put`（整份字节进 V8，峰值 2× 文件大小），而嗅探文件类型
只需前 4KB。三件事本该由后端服务端完成，不该让字节过桥。

- **`blob.copy(src, dst)`**（src 保留）：`BlobBackend` 增 `copy`，local = `fs::copy`、
  s3 = CopyObject；默认实现回落 `get` + `put`。
- **`blob.move(src, dst)`**（src 不再存在）：trait 增 `move_to`，local 同父目录 =
  `fs::rename`（原子、零字节搬运）、跨目录 = copy + unlink，s3 = CopyObject + DeleteObject；
  默认实现回落 `copy` + `del`。`src == dst` 两者均为 no-op（`fs::copy` 同文件语义未定义，
  会截断文件，故显式挡掉）。
- **`blob.readRange(key, offset, len)`**：trait 增 `read_range`，local = seek + 定长读，
  s3 = head 取 size 后 `get_range`（S3 对越界区间返 416，故插件侧先截断）。**短读截断**
  语义——`offset + len` 越尾只返回实际可读字节，`offset` 过尾返回空数组；`offset` / `len`
  为负 / 小数 / NaN 报 `blob readRange: offset must be a non-negative integer`（不静默取整）。
- **能力回落**：FFI 后端三槽报错时宿主回落默认实现（`copy` → `get`+`put`、`readRange` →
  `get` 全量切片），回落也失败则抛**后端原错误**——JS 侧永不因后端能力失败，但回落字节
  过桥（local/s3 均原生支持，回落只是第三方后端的保险）。
- **ABI 10 → 11**：`BlobBackendVtable` 增 `copy` / `move_to` / `read_range` 三槽（vtable
  形状变更 = 必须 bump）。**全部插件须随宿主重编译**（`cargo xtask build`），旧 ABI 产物
  加载即 `plugin ABI mismatch`。ABI 历史注释与 `docs/modules/05`、
  `plugin-architecture.md` / `plugin-development.md` / `dev-guide.md` 的「当前 ABI」表述
  一并订正为 11（此前分别停在 7/9/8）。
- **local 路径映射**：`LocalBlob::fs_path` 走 `LocalFileSystem::path_to_filesystem`（而非手写
  `root.join(key)`）——ABI 11 的三条路径都在文件系统层自己算路径，key 含空格 / 非 ASCII 时
  手写拼接会与 `put`/`get` 的落盘位置编码分叉；已补含中文与空格 key 的 copy/move/readRange
  往返用例钉住。
- **devkit 对齐**：`api-manual.md` blob 三 API 行 + 搬运/区间读用法段 + 已知限制与错误表
  四条；`SKILL.md` 陷阱速查四条；`scenarios.md` 新增场景 25（临时对象转正 + 4KB 嗅探）；
  `README.md` 增 v0.1.47 条目；`sample/global.d.ts` 的 `BlobApi` 增三方法
  （`bin/devkit/` 由 `cargo xtask build` 同步）。另订正 `dev-guide.md` blob 概览表（补三 API）
  与 `docs/modules/00-overview.md` 的 `ABI_VERSION`（8 → 11）。
- **测试**：local copy（src 保留 + ct 随行）/ move（同目录 rename + 跨目录、src 消失）/
  `src == dst` no-op / readRange 截断与越界与非法 key / 含中文与空格 key 往返 / JS 面三 API
  冒烟（含非整数 offset 拒绝）；FFI 适配器三槽转发 + 能力回落 + 「回落也失败抛后端原错误」。

## v0.1.46 —— 同名响应头多值：`json.header` 追加语义 + `Set-Cookie` 双发（CSRF 双提交闭环，未打标签）

**动机**：cookie 会话（v0.1.30）的 CSRF 双提交此前是**半成品**——守卫验「csrf cookie == csrf 头」，
但 `Capture.headers` 单值（`HashMap<String,String>`），登录端点一个响应放不下第二个
`Set-Cookie`，`oj_csrf` 只能经 body 下发再由前端 JS 写 `document.cookie`（sample 的
workaround）。框架层补好多值通道，双提交两枚 cookie 都由服务端签发。

- **`json.header` 追加语义**（行为变更，兼容）：同名头可重复写入有序保留；写回 HTTP 时
  `Set-Cookie` 追加（合法重复，登录双发 `oj_sess` + `oj_csrf` 的唯一通道），其余头同名
  最后一个生效（与旧覆盖写读取语义一致）。`ReqState.headers` / `Capture.headers` 改
  `Vec<(String,String)>`；响应头每请求个位数条，线性扫无性能问题，不上索引。
- **sample 登录/登出改写**：登录同响应双发 `oj_sess`（HttpOnly）+ `oj_csrf`（JS 可读），
  删掉 body-csrf workaround；登出两枚 cookie 一并 `Max-Age=0` 清掉。
- **devkit 对齐**：`api-manual.md` json.header 签名表 + §8 cookie 会话段（双发职责与写法）。

## v0.1.45 —— 发版文档收尾 + `contract.rs` 格式化

v0.1.44 已交付 PR-6 4b 全部功能，但发版自查（devkit 四件逐条对齐 + fmt 门禁）遗留若干收尾，本版本补齐。无功能/行为变更，无新增用户可见 API。

- **devkit 四件对齐**：
  - `api-manual.md` 命令表补回 `oj openapi` 子命令（v0.1.43 新增，此前漏登）；`.schema` 节补 `additionalProperties:false` 运行期拒未声明字段的说明。
  - `README.md` 版本提示补 v0.1.43 `oj openapi` 一行（原本只记了 v0.1.44 `.schema`）。
  - `SKILL.md` 陷阱速查补 `oj openapi --check` 漂移门禁一行。
  - `scenarios.md` 场景 24 重写为自洽可跑：原「验证」curl 与示例 handler 不匹配（GET 打到仅导出 `post` 的路由、`params:{id}` 路由未定义），改为单一 `src/order/_id_/api.ts` 导出 `get`+`post`，curl 预期 400 文案与 `src/contract.rs` 实际报错逐字一致。
- **`src/contract.rs` 格式化**：v0.1.44 提交时未过 `cargo fmt`，本版本补齐（仅空白，无语义改动）。

## v0.1.44 —— PR-6 4b：handler 入参契约（`.schema`）与运行期校验

- **新增 JS 声明面 `.schema`**（与既有 `.route` 完全同构）：在导出的函数对象上分
  **三通道**声明入参契约 —— `params`（路径段）/ `query` / `body`，对应
  `http.params` / `http.query` / `http.body`。
- **声明即执行**：校验在**进 JS 之前**发生（`run_module` 内，与既有「方法未导出 →
  405」同一切面），违反 → HTTP **400** 信封 `{"code":400,"msg":...}`，handler 不被调用。
- **字符串强转**：`params` / `query` 在 HTTP 里只有字符串形态，声明
  `integer`/`number`/`boolean` 时显式强转，转不动即 400；`body` 是真 JSON，不强转。
- **自研最小校验器（`src/contract.rs`），零新增依赖包**：
  - 受支持关键字白名单：`type` / `required` / `properties` / `items` /
    `additionalProperties` / `minimum` / `maximum` / `minLength` / `maxLength` /
    `pattern` / `enum` / `nullable` / `minItems` / `maxItems`；
  - 白名单外（`$ref` / `oneOf` / `format` …）一律 **fail-fast，绝不静默跳过**
    —— 静默放行等于把声明变成不生效的东西（本项目最痛的缺陷类）；
  - `pattern` 用 **Rust `regex`**（已在依赖树，显式声明防漂移；不是 ECMA-262，
    lookahead 不支持，非法即装配期报错）；
  - `params` / `query` 只允许扁平标量 —— 底层是 `HashMap<String,String>`，
    声明 array/object 是永远无法满足的死契约，装配期即拒。
- **配置开关 `server.schema_validation`**：默认 **true（fail-closed）** —— 声明了契约
  却不执行 = 假契约。`.schema` 是全新声明面，当前无人声明，故升级无行为变化。
- **契约单一真源**：内省一次同时取 `route` 与 `schema`（`{route, schema}`，杜绝两趟
  内省漂移）；落在 `RouteRow.schema`，dev 内省与 release `routes.js` 同源；
  `oj build` 把契约写进 `routes.js`（**可选字段**，旧产物缺字段 = 未声明，向后兼容）。
- **`oj openapi` 补出 `parameters` / `requestBody`**：类型取自契约（不再硬编码
  `type: string`）；且 `params` 声明与路由 pattern 实参必须**双向一致**，否则生成期
  报错 —— 否则契约与 URL 会变成两份真源，未声明者不受任何约束。
- **内部合成派发豁免**：`dispatch_meta_handler` 造的是 `query={"path":…}`、空 body 的
  合成请求，走 `validate=false`；外部请求一律校验（缺省即校验）。
- **验证**：`src/contract.rs` 单测 19 项（含击穿：未知关键字不得静默放行、死契约拒、
  键错配不得误拦、强转边界）；bridge 守卫用例 1 项（外部 400 且不进 JS / 内部豁免 /
  合规不误拦）；`oj openapi` 用例 +3；**真 HTTP e2e +2**（400 与开关关闭不校验）。
- 文档：devkit 四件同步（api-manual「入参契约 `.schema`」/ SKILL 陷阱速查 2 条 /
  scenarios 场景 24 / README 版本提示）；`docs/modules/04-oj-cli.md` 同步。

## v0.1.43 —— PR-6 第一步：`oj openapi` 生成 + `--check` 漂移门禁

- **新增 `oj openapi` 子命令**（`oj/src/openapi_cmd.rs`）：从路由表生成 **OpenAPI 3.1**
  （手搓 `serde_json::Value`，不引入额外 crate），并支持 `--check` 漂移校验（PR-6 第一步；
  请求/响应 schema 留待后续步）。
  - `oj openapi -c config.yaml [-d dir] [--base B] [-o out.json]`：生成并打印 / 落盘。
  - `oj openapi -c config.yaml --check`：生成物与已提交 `<dir>/openapi.json` 比对，不一致即
    打印重生成命令 `oj openapi -c ... -d ... [--base ...] [-o ...]` 与差异行、退出码 1
    （CI 漂移门禁）；一致退出码 0。
- **路由发现双模复用既有装配**，避免 dev/release 分叉：
  - dev（`src`，`ts=true`）：逐文件 `bridge_introspector` 内省 `.route` → `RouteTable::build`；
  - release（`dist`，含 `manifests.yaml`，`ts=false`）：读锁 + 各模块 `routes.js`
    （`bridge_default_reader` → `entries_from_value` → `from_entries`）。
- **当前生成物体量为**：路径 / 方法 / 源文件溯源 `x-oj-file` / 派生 `operationId`
  （`^[a-zA-Z0-9._~-]+$`，非法字符转 `_`）/ 路径参数（`in: path` 必填）；`responses` 为占位
  （200 OK）—— handler 仅导出 verb fn + 可选 `.route`，尚无 schema 导出契约，故请求体 / 响应
  schema 待 PR-6 后续步补完。
- **catch-all 处理**：oj 的 `{*path}` 写作非 OpenAPI 合法的 glob，生成时收敛为 `{path}` 并抽
  出路径参数。
- **漂移比对对键序无关**：`canonical` 递归键升序规范化，键序差异不误报；内容差异必被检出。
- **验证**：`oj/src/openapi_cmd.rs` 4 个单测覆盖——`generate_produces_valid_openapi_3_1_*`
  （catch-all 收敛 + 路径参数抽出）、`check_detects_no_drift_and_drift`（篡改 summary 必被检出）、
  `check_roundtrip_writes_then_detects_tamper`（真·`--check` 文件往返：落盘→同物 0→篡改 1）。
- 文档：`docs/modules/04-oj-cli.md` 新增 §6「`oj openapi` 子命令」+ 子命令表行；架构文档同步。

## v0.1.42 —— PR-2 续：流式查询方言级真取消（postgres/mysql）

- **`oj-db-postgres` / `oj-db-mysql` 在 `postgres://` / `mysql://` DSN 下，`db.stream` 取消升级为
  **真取消**：游标单开一条**专用连接**，取消 = 显式服务端中止——
  `pg_cancel_backend(pid)`（postgres）/ `KILL QUERY conn_id`（mysql）+ 断连；服务端查询**立即
  终止**（`pg_stat_activity` / `information_schema.processlist` 中秒级消失），不再等驱动层 drop。
  - 动机：sqlx 0.9 无方言级 CancelToken，且 `Connection` 的 Drop **不通知服务器**（已验证：drop 后
    服务端查询仍跑完）；仅靠断连要等 keepalive 才回收，故取消必须显式发令。
  - `CONNECTION_ID()` / `pg_backend_pid()` 在连接建立时查询并存于 `StreamHandle`，cancel 时经一条
    **独立短连接**发出后 `close_hard`，不影响主池。
- **Any 回退路径（sqlite 等）与 core 后端保持协作式取消**（批间生效，下一批返回
  `{"error":"cancelled"}`）——能力边界：无服务端查询句柄的方言只能协作式。
- **真实数据库验收**（env-gated，`OJ_TEST_PG` / `OJ_TEST_MYSQL`）：`real_*_stream_cancel_kills_server_query`
  钉死「cancel 前 processlist/activity 有慢查询 → cancel 后 ≤5s 无孤儿查询 → 池路径仍正常」，
  修测试自身「轮询连接自匹配 marker」的计量偏差（已加 `id <> connection_id()` / `pid <>
  pg_backend_pid()` 排除）。
- 文档：api-manual `db.stream` 取消语义与错误/限制表同步方言矩阵；SKILL.md 陷阱速查增补。
- 方言能力矩阵（取消语义）：

  | 后端 / DSN            | 流式            | 取消                    |
  |-----------------------|-----------------|-------------------------|
  | `oj-db-postgres` (pg) | 专用连接真流式  | `pg_cancel_backend` 真取消 |
  | `oj-db-mysql` (mysql) | 专用连接真流式  | `KILL QUERY` 真取消     |
  | core / Any (sqlite)   | 池路径真流式    | 协作式（批间）          |

## v0.1.41 —— PR-9：租户声明的服务端绑定

- 新配置 `tenant.require_signed_claim`（默认 **false**，行为不变）：开启后 `http.tenantId`
  **只认验签后的 JWT claim `claims.tenant`**——裸租户头不再自证：
  - claim 与头不符 → 403 `tenant header does not match signed claim`；
  - 无 claim → 403 `tenant requires a signed claim (user.claims.tenant missing)`（即使带头）；
  - claim 命中且无头 → 放行（claim 即来源）；`anonymous_paths` 豁免保持（OIDC 回跳逃生口）。
- 装配期 fail-fast：开关开启但缺 `tenant.enable` 或缺 auth 守卫 → 拒绝启动
  （`validate_tenant_binding`，纯函数可单测）。
- 作用面为 HTTP 前置管线（WS 帧/任务桥为系统上下文，不经此绑定——文档注明）。
- 探测（击穿优先）：验签 claim 六态矩阵（一致/不符/无头/无 claim/无 token/豁免路径）、
  开关关闭回归（旧行为逐字节一致）、装配校验矩阵；实施中探测④抓到「缺 claim 时头被
  放行」的实现漏洞并当场修正为严格 fail-closed。
- 文档：api-manual 租户配置节 + 错误/限制表、tenant-guide 报错表同步。

## v0.1.40 —— PR-4：isolate 内存限额（P0 收口）

- 新配置 `server.js_heap_limit_bytes`（默认 **256 MiB**，下限 32 MiB，装配期 fail-fast）：
  per-isolate V8 堆限额。超限 handler 被 `terminate_execution` 安全终止，返回 5xx 信封
  `js heap limit exceeded (limit N bytes; server.js_heap_limit_bytes)`，**进程存活**。
- **fired isolate 绝不回池**（`RuntimePool::checkin` 单点守卫）：防止 handler 吞掉终止
  错误后把堆已膨胀的坏 isolate 留在池里；WS 帧路径同 Timeout 毒化处置（断连 + Worker
  丢弃），池化任务标记 Failed。
- 覆盖面：HTTP/WS/任务池（RuntimePool::spawn 单点）+ `oj test` / `oj exec` 独立 runtime
  （DRY：`heap_create_params` / `install_heap_limit_callback` / `heap_guard_fired` 三辅助共用）。
- 已知边界（文档登记）：单个 > 限额的巨型分配仍可能触发 V8 Fatal OOM（V8 对新限额的
  二次逼近不重入回调）——进程存活优先于硬顶精确性；稳态超限行为已被击穿测试钉死。
- 实测钉死三条 V8 语义（写进注释）：二次逼近 Fatal、天文数字返回值 CHECK 崩、余量须
  容下在途分配。
- 测试：OOM 击穿（连续两轮 OOM + 池恢复）/ boot 期超限 / 配置校验（默认值 + <32MiB 拒）。
  `docs/dev-guide.md`「仍开放」清单移除内存限额项。

## v0.1.39 —— 流式防护探测：修复取消真语义（DOMException + 有界背压）

> 对新流式面补**对抗性探测用例**（守卫/闸/回收不靠声明靠钉死），两条探测各抓到一个真 bug，随本版修复。

### 探测发现的修复
- **`AbortController.abort()` 此前实际不可用**：运行时未挂 `DOMException` 全局，
  deno_web 的 `AbortSignal.abort()` 构造中断原因即抛 `ReferenceError`——取消从未真正
  触发过（旧测试靠 catch 分支"碰巧"绿）。本版挂载 `ext:deno_web/01_dom_exception.js`
  （`db.stream` 的 signal 取消、`fetch` 的 AbortSignal 均受益）。
- **取消语义改为"干净提前结束"**：`db.stream` 行通道由 unbounded 改为**有界（64 行）**
  ——消费端不拉取时后端拉取同步暂停（真背压），abort 一到立即停止拉取；已缓冲行交付
  完即 done（**不报错**）。旧 unbounded 会提前灌满结果集、取消扑空（探测用例
  `probe_stream_abort_releases_connection` 以 sqlite `max_connections(1)` 泄漏即挂死
  为哨兵抓到）。旧 abort 用例断言已按新语义订正（不再是"拒绝"，而是提前 done）。
- `db.stream` close/abort 路径的 open Promise 二次拒绝收敛（守卫错误时不再叠加
  unhandled rejection）。

### 新增防护探测用例（防"插旗丢防护"）
- db：租户守卫四态全打（无条件拒 / 无租户头拒 / 匹配放行且只见本租户行 / 参数租户
  不符拒）；abort 连接回池哨兵；并发游标交叉隔离。
- server：blob PUT 写面守卫（无 token 401 且不落盘）；流式代分配 key 对穿越文件名
  （`../../evil.sh`）的净化（对象只落 uploads/ 段、root 无逃逸文件、key 可安全回读）；
  文本字段超限 413；多文件各自合规但总和超 multer 总闸 413。

## v0.1.38 —— ABI 10：db 插件流式查询 + blob 流式上传（PR-2/PR-5 Phase B）

> **破坏性 ABI 变更（9→10）**：`DataAccessorVtable`/`BlobBackendVtable` 追加槽位，旧 ABI 9 插件启动即 fail-fast（既有门禁）。
> 第一方插件 `oj-db-mysql`/`oj-db-postgres`/`oj-blob-s3` 已随本版锁步重建（ABI 10）。

### db 流式：插件后端真流式（PR-2 Phase B）
- `DataAccessorVtable` 增 `stream_open/stream_next/stream_cancel/stream_close` 四槽：
  批量 pull（≤100 行/次）+ 信封传输（`{"rows":[...]}` / `{"done":true}` / `{"error":"..."}`，绝不裸 null）。
- `oj-db-mysql`/`oj-db-postgres` 实现游标化流式（`db.stream` 在 mysql/pg 上真流式，不再回落全量）。
  取消为**协作式**（批间生效）：`stream_cancel` 置标志，下一批返回 `{"error":"cancelled"}`；
  `stream_close` 释放游标（连接回池）。sqlx 驱动层拿不到方言级 CancelToken，
  「方言级真取消」（PG CancelToken / MySQL KILL QUERY）为已登记偏差（计划文档 §实施状态）。
- 宿主 `FfiDataAccessor::stream_query`：open 哨兵 `{"unsupported":true}`（第三方未实现流式的
  ABI 10 插件）→ 回落 `db.query` 全量（评审定稿：保 dev/test 一致）；abort 路径由 Drop 守卫
  fire-and-forget `stream_cancel`+`stream_close`，杜绝插件侧游标条目泄漏。
- 事务内 `db.stream` 报错文案更新（去 Phase A/ABI 字样，语义不变：流式只走直连池）。

### blob 流式上传：服务端大文件直落 blob（PR-5 Phase B）
- `BlobBackendVtable` 增 `put_stream_open/chunk/finish/abort` 四槽；进程内 `BlobBackend`
  trait 同步扩展（`LocalBlob` 临时文件 + Drop 守卫兜底清理 + finish rename 转正 + ct sidecar）；
  `oj-blob-s3` 用 multipart（每满 8 MiB 一个 part；abort 取消 multipart 防 orphan parts）。
- **server 流式 multipart**：上传请求体不再整段缓冲——文本字段缓冲并入 body（累计 ≤
  `max_upload`）；文件字段 ≤ `max_upload` 仍缓冲（`http.file(i)` 旧行为不变）；
  **> `max_upload` 的文件字段转流式** `put_stream_*` 直落 blob（单文件上限
  `blob_upload_max`，服务端内存恒定）。multer 总闸 = `max_upload + blob_upload_max`，
  超限 413。blob 直传 PUT 腿同步流式化（`put_stream_open` Err 回落缓冲 put）。
- **JS API（additive）**：`http.files[i]` 新增 `key`/`url`（流式大文件的 blob 对象 key 与
  下载地址，小文件为 null）；`http.file(i)` 对流式大文件明确报错并指路（不再可能静默空字节）。

### 测试 / 文档
- 新增：FFI 适配器流式（哨兵回落/批量 pull/abort cancel+close）、local 流式落盘+abort 清理、
  db 插件离线流式 roundtrip + cancelled 信封、server 流式 multipart 三态（大文件落 blob /
  小文件缓冲 / 超限 413）与 PUT 直传流式腿；真库回归（`OJ_TEST_PG`/`OJ_TEST_MYSQL`）沿用。
- `docs/devkit/` 四件、`docs/db-guide.md` §3.1、`docs/dev-guide.md`、`docs/user-manual.md`、
  `sample/global.d.ts`（`UploadedFileMeta.key/url`）同步；`docs/pr2-pr5-implementation-plan.md`
  登记实施状态与偏差。

## v0.1.37

> 版本分界：`oj/Cargo.toml` 0.1.36 → 0.1.37。上一版：`v0.1.36`。
> 发布点标签：**未打标签**（待发布时 `git tag -a v0.1.37`）。
> 注：`v0.1.36` 仅作为中间边界提交（commit `133f2b4`，config `broker/es` 命名 map 解析修复），
> 未单独打标签，其变更随本版一同发布。

**新增：流式查询 `db.stream`（PR-2 Phase A）**

- **`db.stream(sql, params?, opts?)`（v0.1.37，PR-2 Phase A）**：逐行从后端拉取大结果集，避免
  `db.query` 一次性全量驻留内存（导出 / ETL / 大表遍历场景）。两种形态：
  - **回调形态（推荐）**：`opts.onRow(row)` 逐行回调，回调内可 `await`（如每行 `json.stream` 推一帧、
    或 `db.exec` 落库）；返回 Promise 在流走完 / 中止后 resolve，异常时 reject。
  - **异步迭代器形态（逃生舱）**：不传 `onRow` 时返回 `AsyncIterable<Row>`，可 `for await` 消费。
  - **取消**：`opts.signal`（WHATWG `AbortSignal`）在 `abort` 时由桥接层 `op_db_stream_abort` 通知
    后端 pump 中止；流走完自动移除监听器。桥接层每请求维护流注册表（`ReqState.db_streams`），
    `reset` 换全新 Arc，存活 pump 不会被跨请求串号。
- **实现范围（Phase A）**：核心 `SqlxAccessor`（sqlite / mysql / postgres，经 `Any` 驱动）走真流式；
  后端用 `async-stream` 的 `stream!` 把自有 SQL / 参数 / 池收进生成器状态机（规避 sqlx `Query`
  借用 `&str` 无法返回 `'static` 装箱流的问题）。`InMemoryAccessor` 同样支持（内存行直接 `iter`）。
- **边界（Phase A，ABI 9 不升）**：
  - 仅支持**非事务**目标；`db.tx` 内调用报
    `db.stream within an active transaction is not supported in Phase A (ABI 10 required)`。
  - FFI 插件后端（`oj-db-*`）走 `DataAccessor::stream_query` 默认实现，报
    `backend does not support streaming (ABI 10 required)`——须待 PR-2 Phase B（ABI 10
    vtable：`stream_open` / `fetch_next` / `stream_cancel` / `stream_close`）落地后插件方可流式。
  - 内容与 `db.query` 全量**一致**，差异只在内存形态。
- **文档同步**：`docs/devkit/` 四件已对齐——`api-manual.md` §6 `db` 节新增 `db.stream` 小节 +
  签名入总表 + §13 已知限制全表新增条目；`scenarios.md` 新增「场景 23：大表流式导出」；
  `SKILL.md` 陷阱速查新增三条；`README.md` 文件清单同步。

**随本版发布的 v0.1.36 边界修复（未单独立版）**

- `config`：`broker` / `es` 段放宽为命名 map（旧单对象写法兼容），并修复命名 map 解析**静默丢字段**
  的缺陷（原解析对 `Option<HashMap>` 缺省回退路径漏写字段合并）。资源根 key 多源选择（`--redis` /
  `--blob` / `--es` / `--broker` / `--kafka` / `--rabbit`，v0.1.34）不受影响。

## v0.1.35

> 版本分界：`oj/Cargo.toml` 0.1.34 → 0.1.35。上一版：`v0.1.34`。
> 发布点标签：**已打标签：`v0.1.35`**（已推送 origin）。

**新增：流式响应 / SSE（PR-1）、CORS（PR-3）、应用层 AES-GCM 加密（PR-10）**

- **流式响应 / SSE（`json.stream` / `json.sse`，PR-1）**
  - JS 侧通过 `json.stream(opts)` / `json.sse(opts)` 打开流式通道，返回 `{ write(chunk), end() }`。
    `json.sse` 自动设置 `Content-Type: text/event-stream`，并把每次 `write` 的「数据」包成
    `data: <内容>\n\n` 帧；`json.stream` 默认 `200`，可经 `opts.status` / `opts.contentType` 覆盖。
  - 通道解耦于 isolate 生命周期：`run_with` 结束后 isolate 归还池，但数据通道仍由 `Capture`
    持有并继续向客户端推送；handler 退出后由 `read_capture` 接管 rx 并关闭 tx。超时路径会丢弃
    runtime 与 tx，客户端收到干净的流终止。
  - 限制：流式响应**绕过** `{code,msg,data}` 信封（直接写裸 body）；心跳保活间隔 15s
    （`:\n\n`）；`opts` 仅支持 `status` / `contentType` / `sse` 三个字段。

- **CORS（`server.cors` 段，PR-3）**
  - config 新增 `server.cors: Option<CorsCfg>`；**段存在即启用**，缺省（段缺失）则不挂 CORS 层
    （与现行为完全一致，响应无 `Access-Control-*` 头）。
  - 字段：`origins`（字符串列表）/ `methods` / `headers` / `expose`（暴露响应头）/
    `credentials`（bool）/ `max_age`（秒，`Option`）。`origins` 为空时退化为 `AllowOrigin::any()`
    （放行任意源）；非空时按列表精确匹配。
  - **fail-fast**：`credentials: true` 且 `origins` 为空 → 启动报错（带凭据的 `*` 非法，浏览器
    会拒）。其余字段缺省回落安全值（methods/headers 为空 → 反射请求的方法/头）。
  - 预检（OPTIONS）由 `tower-http::cors::CorsLayer` 在路由前短路，业务 handler 不感知。

- **应用层 AES-GCM 加密（`crypto.aesGcmEncrypt` / `crypto.aesGcmDecrypt`，PR-10）**
  - `crypto.aesGcmEncrypt(plaintext, keyHexOrB64)` / `crypto.aesGcmDecrypt(ciphertext, key)`：
    基于 `aes-gcm 0.10`，输出 `base64( nonce12 ‖ ciphertext ‖ tag16 )`（明文 UTF-8 入）。
  - 密钥支持 16 字节（AES-128）或 32 字节（AES-256）的 hex / base64 编码；**不支持 AES-192**
    （上游 crate 未 re-export），传入 24 字节密钥会返回明确错误。
  - 应用层加解密，密钥由调用方自行保管（不进 config、不托管）——适合对落库/传输前的字段做对称加密。

**向后兼容**：三项均为纯新增，未改 ABI（ABI_VERSION 仍为 9）、未动任何既有 op / 全局对象语义；
既有 handler 与 config 无需改动。

## v0.1.36

> 版本分界：`oj/Cargo.toml` 0.1.35 → 0.1.36。上一版：`v0.1.35`。
> 发布点标签：**未打标签**（本版本改动尚未打标签）。

**修复：`broker` / `es` 命名 map 配置解析静默丢字段（v0.1.34 既有 bug）**

- **现象**：`broker:` / `es:` 写成命名多源 map（`broker: { default: { kind: local }, prod: { kind: kafka } }`）
  时，`default` 条目的 `kind` / `endpoint` 等字段被静默解析为空（如 `kind == ""`、`endpoint == ""`），
  导致 broker/es 装配走错默认实现。单对象写法（`broker: { kind: kafka }`）不受影响。
- **根因**：`BrokerCfg` / `EsCfg` 反序列化走 `single_or_named_map` 的 untagged `OneOrMap` 枚举；
  `Single(T)` 变体因 `T` 未 `deny_unknown_fields`，会把命名 map（`{ default: {...}, prod: {...} }`）
  **误判为单对象**并忽略 `default`/`prod` 键，于是 `Map` 变体永不命中。
- **修复**：给 `BrokerCfg` / `EsCfg` 加 `#[serde(deny_unknown_fields)]`——命名 map 下 `Single(T)`
  因未知键 `default`/`prod` 失败，untagged 正确回退到 `Map` 变体；同时顺带让 broker/es 配置里的
  拼写键（如 `kindd:`）被启动期拒绝，而非静默忽略。无 ABI 变更（ABI_VERSION 仍为 9）。

## v0.1.34

> 版本分界：`oj/Cargo.toml` 0.1.33 → 0.1.34。上一版：`v0.1.33`。
> 发布点标签：`v0.1.34`（已打标签）。

**新增：资源根 key 多源选择（`--redis`/`--blob`/`--es`/`--broker`/`--kafka`/`--rabbit`）**

- **动机**：原 `--db` 可切换测试/执行用的数据库；但 `redis`/`blob`/`es`/`broker`/`kafka`/`rabbit`
  等其余资源根 key 仍只能固定用 config 里名为 `default` 的 profile。一份 config 不能同时声明多源、
  再用同一套 CLI 选源——与「一份配置配多源资源、按需选源」的诉求冲突。
- **行为**：`oj test` 与 `oj exec` 现支持与 `--db` 同形的 6 个新旗标，各自把 config 对应段里
  的命名 profile 选为「默认源」（config 段缺省回退字面 `default`）：
  - `redis` → `config.redis.<profile>`；`blob` → `config.blob.backends.<profile>`；
    `es` → `config.es.<profile>`；`broker` → `config.broker.<profile>`；
    `kafka` → `config.kafkas.<profile>`；`rabbit` → `config.rabbits.<profile>`。
  - 选中的 profile 在装配期被别名为字面 `"default"`：JS 侧 `redis()`/`blob()`/`es()`/`bus()`/
    `kafka("default")`/`rabbit("default")` 等无需改代码即指向选中源。
  - 给定 profile 在 config 段中不存在 → **fail-fast**（提示可用 profile 列表），不静默回落
    `default`（避免误用开发库/错误后端）。
- **向后兼容**：`es`/`broker` 配置段由「单对象 `Option`」放宽为「命名 map，兼容单对象写法」——
  旧的单对象 config（`es: { endpoint: ... }`）经反序列化辅助自动包成 `{ default: ... }`，
  既有配置无需改动；多源则写 `es: { default: ..., other: ... }`。`db`/`redis`/`blob`/`kafka`/
  `rabbit` 段本就是命名 map，语义不变。
- **`--db` 语义保持**：`db` 仍走请求期「字面 default 重定向」（带 `DB("name")` 显式调用不受影响），
  其余轴在装配期把选中 profile 烘焙为 default 别名；`oj test` 的 `--db` 缺省仍回落 `config.db.test`。
- **文档**：`docs/devkit/` 四件 + `docs/modules/02-config.md` + `docs/user-manual.md` 同步多源
  配置示例与新旗标；本 CHANGELOG 本节同步。

**变更：secrets 信封移除 RSA（v1），仅保留 X25519 信封**

- **为什么移除**：v1（RSA-OAEP）密文固定地板约 256B（2048 位）/ 512B（4096 位），短密码
  被撑大；且 config 同时存在 RSA / X25519 两套密钥会产生「`private_key_path` 到底指向哪种」
  的歧义。当前 v1 无人使用，故**整段删除 RSA 路径**，`oj secret keygen` 只生成 X25519 密钥，
  config 里只有一种密钥，不再有歧义。
- **密文长度随明文**：X25519 信封走 X25519 ECDH + HKDF-SHA256 派生会话密钥，**固定地板仅
  约 62B**（版本 1 + 算法 1 + 临时公钥 32 + nonce 12 + tag 16），密文长度≈明文+62B，
  8 字密码约 95 字符（原 RSA4096 同例会 ~735 字符）。
- **CLI 简化**：`oj secret keygen` 去掉 `--bits` / `--alg`，只产 32 字节 `BEGIN OJ X25519
  PRIVATE KEY` / `BEGIN OJ X25519 PUBLIC KEY` PEM（X25519 固定 32 字节，无密钥长度概念）。
- **存量 v1 密文**：解密时明确报错 `sealed value is v1 (RSA) — v1 信封已移除；请用 oj secret
  seal 以 X25519 重新加密`，不静默降级。新密文一律 X25519（信封首字节 `0x02`）。
- **实现**：`PrivKey` / `PubKey` 由「RSA | X25519」枚举收敛为单一 X25519 结构；`seal` /
  `open` 不再做算法派发；依赖保留 `x25519-dalek 3` + `hkdf 0.12` + `aes-gcm 0.10`，
  `rsa` 仅余 `oj-cert` / OIDC 使用（secrets 不再依赖）。

**修复：config 裸键（null 值）解析容错**

- `Config` 的 `db` / `redis` / `plugins` / `kafkas` / `rabbits` / `vars` 等 map 字段与
  `secrets` / `tasks` / `ws` / `db_query` 等段字段，由「裸键按空处理」升级为**完整 null 容错**：
   earlier 的 `#[serde(default)]` 只覆盖「键缺失」，键存在却为 YAML null（如 `redis:` 末无值）
  仍报 `invalid type: unit value, expected a map`。现抽出统一反序列化辅助 `null_as_default`
  （`Option::<T>::deserialize` 对 null/缺失均解 `None` → 回退 `T::default()`，对**真实类型错误**
  如 `redis: foo` 标量仍透传原错不静默吞），并以 `#[serde(default, deserialize_with =
  "null_as_default")]` 应用到上述字段。裸键与显式 `{}` 等价，且 `oj exec` / `serve` / `build`
  共用同一条 `load_from` 路径，一并自愈。

**文档**

- `docs/devkit/` 四件同步：`api-manual.md` §10「secrets」改为「仅 X25519 信封、RSA(v1) 已移除」、
  `scenarios.md` 场景 18 keygen 示例去 `--bits`/`--alg`、`SKILL.md` 陷阱速查改为 X25519
  单算法、`README.md` 索引标注「RSA(v1) 已移除」；`docs/secrets.md` 重写为 X25519 单信封
  （格式 / 命令 / 失败表 / FAQ）；本 CHANGELOG 本节同步。

## v0.1.33（未打标签）

> 版本分界：`oj/Cargo.toml` 0.1.32 → 0.1.33。上一版：`v0.1.32`。
> 发布点标签：未打标签（发版时 `git tag -a v0.1.33 -m "v0.1.33: config 凭据密封（ENC[]）+ DSN/URL 日志脱敏"` 并推送）。

**新能力：config 凭据密封（`ENC[...]`）**

- **`config.yaml` 里的敏感值可以写成密文**：`db` DSN、`redis` URL、`blob` 的
  `access_key/secret_key`、`smtp.*.pass` 与 `xoauth2.access_token`、`ldap` 的 `bind_pw`、
  `auth.jwt_secret`、`oidc` 的 `client_secret`/`secret` 等**任意段、任意深度的字符串值**
  都可写成 `ENC[<base64url>]`，启动时用部署机私钥就地解密。配置泄漏（误提交 git / 镜像层
  / 备份）不再等于密码泄漏——把「N 个密码」收敛成「1 个私钥」。
- **算法**：RSA-OAEP-SHA256 只封 32 字节会话密钥，明文由 AES-256-GCM 加密（信封）。
  明文长度无上限（不再受 RSA 单次 190 字节限制），密文被改一个 bit 会**解密失败**
  而非解出垃圾。
- **解密落在配置解析的 Value 层**（`Config::deserialize` 之前，`src/config.rs`
  的 `load_from`）：`ldap` / `plugins` / `kafkas` 这类不透明段同样覆盖，**配置 schema
  零改动**，将来新增段自动支持。配置里没有 `ENC[...]` 时**完全不碰密钥路径**（旧配置
  逐字节不变，不配私钥照常启动）。
- **密封值只能当值**：落在 mapping **键**位（`ENC[...]: 1`）一律报错，不静默留着密文
  当名字用；数值字段（`server.port`）收到密文会 `invalid type: string`——解密结果必然是
  字符串，这是限制不是 bug；字面量恰好以 `ENC[` 开头且以 `]` 结尾的明文会被当密文硬失败，
  报错里给出换写法的提示。
- **私钥三通道**（优先级高→低）：`OJ_SECRET_KEY`（内联 PEM）> `OJ_SECRET_KEY_FILE`
  （文件路径）> `secrets.private_key_path`（相对 config 目录）。
- **fail-closed**：有 `ENC[...]` 却拿不到私钥（或解密失败/密文被篡改）→ **启动报错退出**，
  绝不静默把密文当明文用（那会连上一个名叫 `ENC[…]` 的密码）。
- **新增 `oj secret` 子命令**：`keygen`（生成密钥对，私钥自动 chmod 600、拒绝覆盖）、
  `seal`（明文 → `ENC[…]`，**默认读 stdin**，避免明文进 shell history/`ps`）、
  `open`（排障，走与启动同一条私钥通道）。

**修复：DSN / URL 明文进错误与日志（宿主 + 插件两侧）**

- 宿主：`db_backend.rs` 未知 scheme 与「非 sqlite DSN」两条报错、`app.rs` 里 redis URL
  的 warn，原先会把**含密码的整串**原样打出，而 `server::logging` 会把终端输出完整镜像
  落盘 → 密码明文进 `logs/`。
- 插件（同一条泄漏链的另一端）：`oj-kv-redis` 的三条连接错误、`oj-bus-rabbitmq` 的
  连接错误同样原样带 URL，现一并脱敏（插件只依赖 `oj-plugin-ffi`，故本地同口径实现）。
- 统一为「凭据段打 `***`、host/库名保留」（如 `mysql://***@127.0.0.1:3306/app`、
  `redis://***@127.0.0.1:6379/1`），排障信息不丢。

- **运维约束（写进文档）**：`OJ_SECRET_KEY` 内联 PEM 会出现在 `/proc/<pid>/environ`、
  `docker inspect`、k8s pod spec 与 CI 的 env 回显里，**只适合临时排障**，常态用
  `OJ_SECRET_KEY_FILE` / `secrets.private_key_path`；信封不带 key-id，**每环境须用独立
  密钥对**（同一对密钥下 dev 密文粘进 prod 照样能解）。`keygen` 缺省 2048 位，长期密钥
  建议 `--bits 4096`。

**文档**

- `docs/devkit/` 四件同步：`api-manual.md` §10 新增「secrets —— 凭据密封」并补 fail-fast
  表一行、`scenarios.md` 新增场景 18（照抄即可跑）、`SKILL.md` 陷阱速查新增三条、
  `README.md` 索引标注版本特性。

## v0.1.32（未打标签）

> 版本分界：`oj/Cargo.toml` 0.1.31 → 0.1.32。上一版：`v0.1.31` → 38c05eb。
> 发布点标签：未打标签（发版时 `git tag -a v0.1.32 -m "v0.1.32: ldap search 支持 bindDn/bindPw 覆盖 + rustls CryptoProvider 修复"` 并推送）。

**修复（oj-ldap 插件 + bridge + bootstrap.js）**

- **`ldap.search` / `ldap.searchPaged` 支持 `bindDn` / `bindPw` 覆盖本次查询绑定**：
  此前 `bootstrap.js` 的 `search`/`searchPaged` 组装 op 时漏带这两个字段，导致经
  `opts.bindPw` 传入的服务账号密码永远到不了插件，搜索退化为匿名绑定（AD 报
  `operationsError: 必须先完成 bind`）。现 bridge（`src/bridge/ldap.rs` 的
  `validate_call`）与 `bootstrap.js` 均透传 `bindDn`/`bindPw`，插件
  `effective_bind` 将其与 config 的 `bind_dn`/`bind_pw` **合并（取一即可，另一个回落 config）**。
  该特性用于把服务账号**密码作为运行时参数**传入，避免落配置/源码。
- **oj-ldap 插件 `init` 安装 rustls 默认 `CryptoProvider`**：独立 cdylib 自带一份 rustls，
  宿主侧装的 provider 不覆盖，未安装时 `ldaps://` / `start_tls` 路径会 panic
  （`Could not automatically determine the process-level CryptoProvider`）。现
  `init` 调用 `rustls::crypto::aws_lc_rs::default_provider().install_default()`。
- **config 校验放宽**：`ldap:<inst>` 允许只配 `bind_dn`（密码经 `search` opts 运行时传入）；
  仅「有 `bind_pw` 却无 `bind_dn`」仍报错。

**新增（sample）**

- `sample/ldap_verify.ts`：复刻 PHP 的 AD 鉴证流程，验证 oj-ldap 正确性；服务账号 DN 留
  `sample/config.yaml`，**密码走 `oj exec … -- <account> <password> <adminPassword>` 运行时参数**。

**文档**

- `docs/devkit/api-manual.md`：`SearchOpts` 补 `bindDn`/`bindPw` 说明，修正 config
  `bind_dn`/`bind_pw` 不再强制成对的规则与错误文案。
- `docs/devkit/SKILL.md`：补 `search` 匿名绑定 `operationsError` 与「密码走参数」陷阱。

## v0.1.31（已打标签 v0.1.31）

> 版本分界：`oj/Cargo.toml` 0.1.30 → 0.1.31。上一版：`v0.1.30` → adc1a25。
> 发布点标签：`v0.1.31`（38c05eb）。

**破坏性变更（CLI 子命令重命名）**

- **`server` 子命令重命名为 `serve`**：`oj server` → `oj serve`（更符合动词命名；
  `oj/src/args.rs` 的 `Commands`/`Command` 变体由 `Server` 更名为 `Serve`、参数结构
  `ServerArgs` 更名为 `ServeArgs`，子命令 token 由 clap 派生为 `serve`）。旧 `oj server`
  不再可用。运行时提示文案（`oj serve listening on ...`、`oj serve daemonized (pid ...)`、
  `oj serve: <err>`）同步更新。

## v0.1.30（2026-09-28，已打标签 v0.1.30）

> 版本分界：`oj/Cargo.toml` 0.1.29 → 0.1.30。上一版：`v0.1.29` → e6ad218。
> 发布点标签：`v0.1.30`（adc1a25）。

**特性（genoffice 上游缺口 oj-1 ~ oj-8 一批合入；ABI bump 8 → 9，全部插件须重编译）**

- **模块加载器（oj-1/oj-2，v0.1.30）**：bare specifier 完整实现 Node `exports` 封闭语义
  （字符串形态 / 条件对象 import·require·node·default / 子路径键 / `./x/*` 与裸 `*` 模式键 /
  数组 fallback；有 `exports` 即接管、未命中报错**不回落** legacy：ERR_PACKAGE_PATH_NOT_EXPORTED
  风格文案）；pnpm 布局可用（解析全程不 realpath，符号链接视图直读）——`module → main → index.js`
  legacy 仅在无 `exports` 时生效。CJS 包装支持相对 require：`./x` 候选 `.js/.json/index.js`、
  JSON 模块、循环 require 返回部分 exports（Node 语义）、相对路径钳制在 project root 内、
  `node:` 内建报 `Node builtin 'path' is not available in oj runtime`。
- **wasm 胶水 Web API（oj-3，v0.1.30）**：新增全局 `atob`/`btoa`（标准 base64，非法输入
  抛 `InvalidCharacterError`）与 `crypto.getRandomValues(view)`（任意 TypedArray view，
  非 view 抛 TypeError，单次 ≤65536 字节对齐 WebCrypto）；`WebAssembly.instantiate`
  经 L1 实测（oj/tests/e2e_wasm.rs）——wasm-bindgen 类引擎包可进 oj runtime 的判定面已打通，
  剩余按"引擎包兼容性清单"逐包验证。
- **cookie 会话鉴权（oj-4，v0.1.30）**：oj-auth cfg 新增 `cookie` 段（缺省关闭=行为不变）：
  `{enabled, name:"oj_sess", same_site:"Lax", secure, ttl_secs:86400, csrf_cookie, csrf_header:"x-csrf-token"}`。
  判定序：匿名 → Bearer → cookie 会话（session cookie 值 = 同 secret JWT）→ 统一 401
  （`missing or invalid bearer token`，不泄露哪条路失败）；cookie 会话的非安全方法叠
  **CSRF 双提交**（csrf 头须等于 csrf cookie，否则 401 `missing or invalid csrf token`）。
  登录/登出端点是 JS 业务路由职责（sample/src/auth/ 有示例：HttpOnly `oj_sess` +
  非 HttpOnly csrf cookie）。**WS 握手过守卫**（js_route_guarded：method="GET" + 全头 JSON，
  401 不升级）——存量部署需把 ws 路径加进 `anonymous_paths`（sample 已补）。
  行为变更：WS 从此在守卫面内。
- **大文件上传直传（oj-5，v0.1.30）**：① JS `blob.uploadUrl(key, opts?)`（opts 缺省
  `{"kind":"put"}`；s3 后端返回 15min 预签名 PUT URL；multipart 形态暂返回 Err——
  object_store 无 multipart presign API，单发 PUT 已解 10MB/30s 痛点，>100MB 待真实需求）；
  ② 新直传路由 `PUT {base}/blob/{key}`：走鉴权守卫（Bearer/cookie 即令牌），体积上限
  独立 `server.blob_upload_max_bytes`（默认 1 GiB），不经 JsActor（无 30s）；handler 面
  `max_upload_bytes` 不变。请求体按路径分档限长（blob 腿 1 GiB / 其余 2×10MB 裸 413），
  **移除全局 DefaultBodyLimit**——handler 面内存 DoS 上限不因直传抬升。
  ③ 路由级 timeout：`server.route_timeouts: [{pattern, timeout}]`（段语义同
  anonymous_paths，按声明序首个命中，匹配含 base 全路径；配置非法启动 fail-fast）。
- **WS 房间原语（oj-6，v0.1.30）**：`ws.join(room)` / `ws.leave(room)`（ws handler 内，
  连接身份自动取）、`ws.broadcast(room, data)` → 送达数（socket.io 除己语义；HTTP handler
  可调，conn=0 不排除任何人）、`ws.roomSize(room)`（任意上下文）。进程内单例 hub，
  断连自动摘除；跨实例扇出仍走 bus。
- **blob Range（oj-7，v0.1.30）**：local 内联下载支持 `Range` 单区间（`a-b`/`a-`/`-N`）→
  206 + Content-Range + Accept-Ranges；越界/空文件 416（`bytes */len`）；多区间/非法
  Range → 200 全量（单区间覆盖 pdf.js/媒体 seek 场景）。s3 302 腿不动。
- **自定义响应头（oj-8，v0.1.30）**：`server.response_headers`（全局）+
  `server.static_sites[].headers`（per-site 覆盖同名全局值）；施加动态信封/静态站点/blob
  响应面；**框架自有头永远优先**（配置头只补缺，Content-Type/Location 等不可覆盖）。
- **ABI 9（破坏性，插件必须重编译）**：`AuthGuardVtable.verify` 四参化
  `(path_no_base, method, authorization, headers)`——headers 为全部请求头 JSON（小写名→值），
  cookie 会话与 CSRF 判定材料都在其中；`BlobBackendVtable` 增 `upload_url(handle, key, op)`。
  `xtask` 第一方插件清单补 `ldap`（此前 `cargo xtask build` 漏装 oj-ldap，bin/plugins
  会滞留旧 ABI 产物）。

**修复**

- 模块加载器：相对 require 原可 `../../` 逃出 project root——新增 `ensure_within` 钳制。
- `cargo xtask build` 漏构建 oj-ldap（PLUGINS 清单缺项）。

**文档**

- `docs/devkit/` 四件同步本版用户可见变更（api-manual §5/§6/§7/§8/§10、SKILL 陷阱速查、
  scenarios 新增 5 场景、README 版本行）；`docs/plugin-architecture.md` ABI 版本号 8 → 9。

## v0.1.29（2026-09-28，已打标签 v0.1.29）

> 版本分界：`oj/Cargo.toml` 0.1.28 → 0.1.29。上一版：`v0.1.28` → 515c33f。
> 发布点标签：`v0.1.29`（终审通过后打在发布分支末端）。

**特性（oj exec 子命令）**

- **`oj exec <file.ts|js>`（v0.1.29）**：直接执行 ts/js 脚本，完整注入后端全局
  （json/db/kv/blob/bus/es/fetch/ws/log/plugins/cert/jwt/bcrypt/crypto/oidc/ldap/mail/mq，
  经 `assemble_backend` 装配，与 server 同源）。`console.*`/`log.*` 终端 stdout
  直出；`--log-file` 双写 JSONL（打开失败仅告警不中断）。`--` 之后 argv 注入
  `globalThis.args`。脚本可 import 项目根内 .ts/.js（须带显式扩展名）。
  专题手册：`docs/exec-integration.md`。
  - CLI：`exec <file> [-c config] [-d dir] [--db name] [--log-file path] [-- arg...]`
  - **与 server 的装配差异（有意为之）**：无证书门禁；迁移默认 off（仅 config
    显式 `migrate_on_start` 才执行，server dev 缺省 auto——两命令相反，勿混用）；
    无 KillSwitch（同步死循环 Ctrl-C 兜底）；`sql_guard=deny` 的库上脚本须
    `db.asSystem()`；`console` 仅 exec 可用（server/test runtime 无此全局）；
    `json.*`/`finish` 空转（无 ReqState 消费方）。
  - **拆分重构（行为不变）**：`App::from_config` 拆出 `assemble_backend`——
    `Backend = { stable, auth_guard, make_bridge_of }`，StableState 单源；
    `schema::reconcile_all` 独立化；`mail::install_mail_deliver` 显式化
    （server 经 Bridge 构造、exec/test 手工 runtime 经 assemble_backend 各装一次）。
    已知次序差异：多故障场景下 fail-fast 报错先后序有变化（如证书门禁错误改为
    后端装配错误之后才报出），单故障场景报错文案不变。

## v0.1.28（2026-09-25，已打标签 v0.1.28）

> 版本分界按仓库约定落在 `oj/Cargo.toml` 的递增提交上（本版 `0.1.27 → 0.1.28`）。
> 发布点标签：`v0.1.28`。上一版：`v0.1.27` → `465322c`。

**修复**

- **Linux 自带 glibc 发行包 `--daemon` 启动即退（v0.1.28）**：根因是 daemon 化走
  `current_exe()` re-exec 真实二进制 `oj.bin`，kernel 按 `oj.bin` 的 PT_INTERP
  （系统 `/lib64/ld-linux-x86-64.so.2`）加载，绕开了 deploy.sh 启动器精心构造的
  打包 glibc（`ld-linux --library-path lib/`），glibc 版本低于产物需求的宿主上
  re-exec 后即退出。修复：启动器 export `OJ_BUNDLED_LD` / `OJ_BUNDLED_LIB` 标记，
  `daemonize()` re-exec 时优先经打包 ld-linux + `--library-path` 启动（非打包形态
  env 缺省，行为不变）。
- **Windows CI 单测 `app::tests::resolve_static_sites_*` 报 InvalidFilename（code 123）**：
  测试夹具 `tmp_dirs` 用 `{names:?}` Debug 格式拼临时目录名，`[`/`"` 是 Windows
  非法文件名字符；改用 `names.join("_")`。纯测试修复，无行为变更。

**特性（PRD `docs/prds/event-cqrs.md` v2 §9 阶段 1：任务域事件化）**

- **双模长任务（v0.1.28）**：`src/tasks/` 下的任务文件按**导出探测**分流——
  导出 `loop_body` 命名导出的文件走**池化任务**（新）；其余（顶层 await 驱动，如
  MQ 消费循环）走存量 TLA 监督器，行为与旧版完全一致。
  - 池化任务三钩子：`setup`（连接时执行一次，可缺省）/ `loop_body`（每轮调用，
    **必须命名导出**，超时 `tasks.pool.loop_body_timeout_ms` 默认 5s——超时或异常
    → teardown 收场、状态 Failed）/ `teardown`（停止/失败/停机时执行，尽力而为不承诺完成）。
  - 池化任务**不需要** `tasks.stopping()` 轮询与 `tasks.sleep()`：每轮 loop_body 返回
    后由 worker 按注册表 desired 位决定是否再调一轮；停机时先跑 teardown 再退出。
  - `tasks.pool.workers`（默认 4）个常驻 worker 线程，任务静态轮转分配（本地轮换，
    无共享调度器）；任务模块在 worker runtime 上预载一次（V8 模块缓存，零重编译）。
- **cron 定时任务（v0.1.28）**：`tasks.crontab`（默认 `task/crontab.yaml`，**相对
  `tasks.dir`**，条目路径同）逐行 `分 时 日 月 周  路径`，5 字段自研解析（`*/n`、列表、
  区间、周字段 7=周日）；单驱动调度器到点派发一次性作业（整模块跑一次、跑完释放
  Worker，先写 next_run 再派发防重入）。坏行 fail-fast（报错带 `:行号:`）；与池化
  任务同名拒启；cron 文件用普通命名（`task_*.ts` 会被扫描器收编成长任务）。
- **任务管理 API（v0.1.28）**：`{base}/tasks` 控制面——`GET {base}/tasks`（`?type=long|cron`）、
  `GET/PATCH/DELETE {base}/tasks/{name}`（PATCH 仅接受 `{enabled, cron}`）、
  `GET .../{name}/logs`、`POST .../{name}/start|stop|reload|run-once|enable|disable`。
  鉴权（AuthGuard）与租户头语义与业务路由**完全一致**；跨 kind 命令返回 400 并给提示
  （cron 用 enable/disable，long 用 start/stop）；**run-once 仅 cron 任务**（long 400、
  运行中 409、无任务池 503）；DELETE 仅运行时注销（文件仍是事实源）。任务为实例级
  资源，本期无按租户隔离的视图。
- **任务事件（v0.1.28）**：薄事件信封 `{eventId, eventType, timestamp, payload}`
  （camelCase 契约，FR-EB-005；内存池：JSONL 日志 `tasks.event_log.path`（默认
  `logs/task-events.jsonl`，超 `max_mb`（默认 16）轮转 `.jsonl.1`）+ 1000 条环形缓冲，
  `logs` 端点可查）。
- **轮间节奏（v0.1.28）**：池化任务每轮 `loop_body` 返回后框架按
  `tasks.pool.interval_ms`（默认 100ms；**`0` = 不限制**，立即轮转，压测语义）sleep
  再调下一轮——防 trivial loop_body 空转独占 Worker。
  **性能对比（同机 11s 窗口实测）**：单任务 kv get+set + log.info——无节奏 60,149
  轮/s、CPU 峰值 54.7%、6 万行日志/s；默认 100ms ~9 轮/s、CPU 4.7%。4 任务 kv
  get+set——`interval_ms: 0` 聚合 247,752 轮/s（每任务 ~62,000，4 Worker 各烧一
  核，CPU 峰值 133.7%）；默认 100ms 聚合 39 轮/s（每任务 ~10）、CPU 12.5%。
  多任务轮转公平性有 BDD 测试（`given_two_loop_tasks_when_pool_runs_then_both_advance`）。
  调优建议（写放大核算、增量游标、长轮询走 TLA）见 `docs/devkit/api-manual.md`
  §6「性能特征与调优」。

**特性（ldap 轴，v0.1.28）**

- **LDAP 目录与鉴证**：新 cdylib 插件 `oj-ldap`（ldap3 0.12.1 纯 Rust 客户端，
  `tls-rustls-aws-lc-rs`，零 ring/零 C 库）+ 宿主 `ldap.*` 全局。配顶层 `ldap:` 段
  （实例名 → url/bind_dn/bind_pw/timeout_ms/start_tls/tls_skip_verify）即启用：
  - JS API：`ldap.bind(dn,pw): Promise<boolean>`（凭据被拒返回 false，不抛；
    连接/协议错抛异常）、`ldap.search(base,{scope,filter,attrs})`、
    `ldap.searchPaged(...)`（RFC 2696 分页聚合，pageSize 默认 500）、`ldap.whoami()`、
    `ldap.compare(dn,attr,val)`；`ldap === new LDAP("default")`，命名实例 `LDAP(name)`。
  - 返回条目 `{dn, attrs:{k:[v]}, bin:{k:[base64]}}`（二进制属性 base64 编码）。
  - 连接模型：每调用独立 connect → 服务账号绑定 → 操作 → unbind（无连接池；
    用户凭据绝不共享连接）；`bind_dn`/`bind_pw` 成对，不配则匿名 search。
  - 装配：新轴按轴 dlsym（ABI 不变，加轴零破坏）；`ldap:` 段与 `plugins.ldap`
    透传皆非空时装配期 fail-fast（二选一，防静默遮蔽）；宿主/插件双侧白名单校验
    （未知键/坏 url 启动即报错）。
  - 文档：devkit 四件套同步（api-manual §6 ldap 节 + §13 限制表、SKILL 陷阱、
    scenarios 场景 11「LDAP/AD 登录鉴证」）。

**配置（新增）**

```yaml
ldap:
  default:
    url: ldaps://dc.example.com:636
    bind_dn: cn=svc,ou=app,dc=example,dc=com
    bind_pw: "change-me"
    timeout_ms: 5000

tasks:
  pool:
    workers: 4                  # 池化/cron 任务 worker 线程数
    loop_body_timeout_ms: 5000  # 单轮 loop_body 看门狗超时
    interval_ms: 100            # 轮间节奏（每轮返回后 sleep 再下一轮，防空转独占 Worker）
  crontab: task/crontab.yaml    # cron 清单（tasks.dir 相对）；缺省不启用
  event_log:
    enabled: true
    path: logs/task-events.jsonl
    max_mb: 16
```

**兼容**

- 存量 TLA 任务（MQ 消费等）零改动：探测不到 `loop_body` 即归入旧监督器；
  `tasks.stopping()`/`tasks.sleep()`/退避重启语义不变。
- 不启用池化任务 / cron 时（无 loop_body 导出、无 crontab 文件）不创建任务池，
  零开销。

详见 `docs/prds/event-cqrs.md` v2（评审修订版）与 `docs/devkit/` 四件套。

**构建产物压缩升级（v0.1.28）**：`oj build` 默认 minify 从 codegen 级（去空白/注释）
升级为 **swc_ecma_minifier 全量压缩**——死码消除 + 表达式压缩 + **函数内局部变量名
混淆**（基础混淆）。mangle `top_level=false`：顶层/导出名不动（跨文件 import 与
routes.js `file` 字段不受影响），`json`/`db`/`http` 等注入全局是属性访问、不是绑定，
天然不被碰。产物确定性不变（同输入 tgz 字节一致）。`--no-minify` 排障逃生门不变。
依赖：新增 `swc_ecma_minifier 36`（与 deno_ast 0.53.3 的 swc 族对齐）、deno_ast 加
`visit` feature。文档：`docs/devkit/api-manual.md`「构建与发布」产物表。

**文档人话化与对齐（v0.1.28）**：全套对外文档（devkit 四件 + `user-manual` / `dev-guide` /
`db-guide` / `testing` / `ops-manual` / `tenant-guide` / 插件文档 / 专题 12 件 / 根 `README`）
拆长句、去 AI 腔，按新人视角补「给谁读/什么时候读」与首次术语解释；顺带修一批与代码的
漂移——README/ops-manual 的 build/test/clippy 命令补 `--release` 并改走 `cargo xtask build`
+ `bin/oj`（v0.1.27 起产物归置 bin/）、结构检查清单 S001–S007→S001–S008、
`docs/modules/` 的 `ABI_VERSION 7→8` 与第一方插件 8→9（补 `oj-mail` 行）、
`scenarios.md` 索引补齐场景 9/10。

## v0.1.27（2026-09-25）

> 版本分界按仓库约定落在 `oj/Cargo.toml` 的递增提交上（本版 `0.1.26 → 0.1.27`）。发布点标签：
> **`v0.1.27`**（annotated，打在标签状态修订提交上）。上一版：`v0.1.26` → `b91a611`。

**特性**

- **`_name_` 目录段即路径参数（v0.1.27）**：文件系统中的动态参数目录段用 `_name_` 整段
  表示（避免 `{}` 进文件路径带来的 shell 转义成本），映射 URL 时转换为 `{name}`。
  例：`src/user/_id_/api.ts` → `/v1/api/user/{id}`；`src/_aa_/bb/_cc_/api.ts` →
  `/{aa}/bb/{cc}`。模块段同样适用。
  - dev 建表、dev 目录镜像兜底、release（`oj build` 生成的 routes.js）三链路同口径；
    兜底经 `_x_` 段下降（带回溯，对齐 matchit 静态优先）并提取参数，复用 `decode_params`
    走私防线。
  - 谓词：整段 `_name_`（首尾各一个下划线、内部名不以 `_` 开头/结尾、不含 `{}`）。
    `__x__`/`___`/`_a{b}_` 保持字面；`_shared`/`_platform` 等无尾下划线目录不受影响。
  - **`oj build` 构建期 pattern 试插校验**：非法 pattern / 同位异名参数在 build 期即失败
    （此前要到部署启动才爆）。
  - **告警**：`.route` 值匹配 `_name_` 形态（在 `.route` 中它是**字面段**，参数写 `{name}`）
    与 `_name_` 形态模块名（同位异名双模块部署启动会结构冲突）——dev 启动与 oj build
    均打 warn（`warning: ` 前缀，不致命）。
  - **启动路由清单改统计输出**：不再逐行打印 METHOD/PATH/FILE 三列表，改为一行
    `routes: N method-row(s), N pattern(s), N api file(s)`；路由错误与冲突仍逐条
    输出具体 method/pattern/文件（dev 告警 + release 硬失败不变）。
- **多静态站点（`server.static_sites`，v0.1.27）**：静态站点从单 `--app-path` 扩展为
  **前缀→目录映射**的多站点。legacy `server.app_path` + `server.app_prefix` 对保持
  不变（单站点特例）。
  - 配置：新增 `server.static_sites: [{prefix: "/docs", path: "dist/docs"}]` 列表；
    `path` 相对 config 目录解析。CLI：`--app-path` 可重复——裸 `dir`（至多一次，
    覆盖主站点 `app_path`）或 `prefix=dir`（如 `--app-path /docs=dist/docs`，同前缀
    覆盖/新增 `static_sites` 条目，CLI 优先）。
  - 请求期 **最长前缀命中**（`/` 为兜底 catch-all）：`/docs/api/x` 优先命中 `/docs` 站
    胜过 `/` 站。命中站点内未命中 → **仅该站** SPA 回落，**不跨站**；meta JSON
    （`html_meta`）按命中站点各自的根目录解析。
  - fail-fast：归一后前缀重复（报两条来源）或目录缺失 → 拒绝启动。
    `spa_fallback` / `html_meta` / `html_meta_handler` / `html_cache_control` 仍为
    全局开关，对各站点一致生效。

**升级注意（breaking-adjacent）**

- 存量项目若已有**字面目**的 `_x_` 目录（如 `_v1_/`），升级后其段将变为参数段：URL 仍
  可达（实参 `_v1_` 落进参数），但 handler 会收到非空 `http.params`，启动 banner 的
  路由表会显示 `{x}` 形态。确有字面需要的目录请避免首尾下划线写法。

## v0.1.26（2026-09-22）

> 版本分界按仓库约定落在 `oj/Cargo.toml` 的递增提交上（本版 `0.1.25 → 0.1.26`）。发布点标签：
> **`v0.1.26`**（annotated，打在标签状态修订提交上）。上一版：`v0.1.25` → `e2e4c60`。

**特性**

- **302 redirect 原语（`json.redirect`，v0.1.26）**：此前 oj 无 redirect 原语，要跳转只能
  手工拼 `json.header("Location", url)` + `json.fail(302, …)`——能跑通，但拼出来的是
  **失败信封体**（浏览器虽忽略，非标准形态）。本版新增原语，遵循 RFC 9110 §15.4：
  - `json.redirect(url, code?)`：3xx + `Location`；`code` 非 3xx 一律回落 302（原语层面
    杜绝「200 + Location」的畸形响应）；空 url 忽略 `Location`。
  - body 按 §15.4 SHOULD：含目标链接的短超文本注记（`<a href="…">{reason}</a>.`，
    `net/http` Redirect 同款形态）；**HEAD 请求豁免为空 body**；content-type 默认
    `text/html; charset=utf-8`（`json.header` 显式设置的优先，大小写不敏感）。
  - 具名封装（语义即注释，对应五个标准 3xx）：`movedPermanently`(301) / `found`(302) /
    `seeOther`(303，跟随后改 GET) / `temporaryRedirect`(307，方法/体保持) /
    `permanentRedirect`(308，永久 + 方法保持)。
  - 典型场景：权限校验后把请求 302 到 `blob.url()` 给出的 S3 预签名 URL，浏览器两跳
    直取对象（样例 `sample/src/redirect/`；devkit `scenarios.md` 场景 8）。
  - 落点：`src/bridge/json.rs`（`op_json_redirect` + reason phrase/HTML 转义）、
    `src/bridge/mod.rs`（op 注册）、`src/bridge/bootstrap.js`（`json.redirect` 及具名封装）。
    测试：根 crate 单测（默认 302/显式 307/非 3xx 回落/具名封装/转义/HEAD 空 body）+
    oj e2e（302 首跳注记、HEAD 空 body、回落、seeOther 303）。

## v0.1.25（2026-09-21）

> 版本分界按仓库约定落在 `oj/Cargo.toml` 的递增提交上（本版 `0.1.24 → 0.1.25`）。发布点标签：
> **未打标签**（本节随实现提交，标签动作未执行）。上一版：`v0.1.24` → `49d3963`。
>
> 本版回应下游消费方（plane）提交的「平台能力缺口」清单（`docs/ever/upstream-pr-platform-capabilities.md`）。
> 复核结论：清单里两项**平台早已具备**——「邮件试发 + 结果回执」= v0.1.19 的 `mail.send`/`sendSync`
> 内联投递结果 + `mail.result`（bus 与回查双通道）；「SPA 深链回落 + 按路由 meta」= v0.1.20 的
> `server.app_spa_fallback` + `server.html_meta`。根因是**下游 vendored 的 oj 落后 13 个小版本**
> （`oj-module/bin/.oj-version = v0.1.11`），不是能力缺失；平台侧为此补了一处**误导下游的文档硬伤**。
> 真正缺的两项在本版补齐：**数据驱动的 per-route HTML meta 注入**（静态 JSON 只能覆盖构建期已知
> 路由，issue 标题这类**按数据**的 SEO/IM 预览要它）与**部署期常量读口**（下游只能把 `WEB_URL`
> 编译进产物）。清单第三项（契约 codegen 的 multipart）**不在本仓**——落点是框架件 `oj-module`
> 的 `packages/cli/src/contract/*`，本仓后端早已支持（multer 解析 + `http.files`/`http.file(i)` +
> `blob.put`），仅需纠正其文档里臆造的 `field()`/`storeBlob` 名字。

**特性**

- **动态 HTML meta（`server.html_meta_handler`）**：配一个**业务 handler 的路由路径**，送静态 HTML
  前内部派发它（GET，`?path=` 传**已剥 `app_prefix`** 的站点内路径），用返回的 JSON 注入
  `<head>`——与 `html_meta` **同一白名单键**（`title`/`description`/`canonical`/`og:*`/
  `twitter:*`）与**同一转义**，另可带保留键 `cache_control` 覆盖本响应缓存头。静态
  `<html_meta>/<path>.json` 打底、动态**按 key 覆盖**（异名保留）。
  - **注入是替换不是追加**（`inject_head`）：浏览器与爬虫只认**第一个** `<title>` / 同名
    `<meta>`，故先摘掉 head 里同名的既有标签再放新标签——壳里写死的 `<title>App</title>`
    也能被接管（否则「注入成功」是假的：文档里两个 title，生效的仍是旧那个）。`<script>`/
    `<style>` 内容当不透明文本整段跳过；`og:*`/`twitter:*`/description/canonical 一并去重。
  - 顺带修掉 v0.1.20 继承来的 `to_lowercase()` 索引错位隐患（大小写变换会改字节长度，非 ASCII
    前文会让注入点错位）→ 改 ASCII 不敏感**字节**扫描。
  - 为什么是 handler 而不是「注册回调」：oj 的扩展面只有路由 handler（复用既有超时/日志/
    `RequestInfo` 形态，零新形态），且构建期 JSON 与运行期数据的分工一目了然。
  - **恒以匿名身份派发**（`tenant_id = None` + `anonymous = true`，租户头/请求头/请求体一律不
    传递；`http.tenantId` 恒 `null`）。这是安全边界而非省事：页面请求带什么头由客户端决定，
    若透传 `X-Tenant`，① `sql_guard: deny` 下构造器会把**攻击者指定的租户**当过滤条件（匿名
    访客即可把某租户的行读进公开 meta），② `db.asTenant` 的三道门禁要求 `tenant_id` 为空，
    透传会让它必抛。按租户取数只有一条正路：handler 从 URL 派生 id → `db.asTenant(id)`
    （需 `tenant.allow_as_tenant: true`）。该 handler **不需要**进 `anonymous_paths`，被外部
    直接访问时仍受守卫约束。
  - **fail-open**：未命中/非 2xx/超时/非 JSON/信封 `code != 0` → WARN 后按静态结果送出；`cache_control`
    类型写错只丢该键（其余 meta 照常）。装配期 **fail-fast**：路径必须命中一个 **GET** 路由
    （拼错不静默降级——后果只在爬虫/IM 预览侧可见，留给运行期等于让配置撒谎）。
  - 落点：`src/config.rs`、`server/src/lib.rs`（`static_page` / `dispatch_meta_handler` /
    `inject_head` + `strip_conflicts` / `element_at` / `attr_value` / `find_ci`）、
    `oj/src/app.rs`（`validate_html_meta_handler`）。顺带把 `handle()` 内的 `run` 闭包提成自由
    函数 `run_route`（闭包部分移动 `st`/`headers`，静态兜底就没法再借用它们——与
    `strip_app_prefix` 同款理由）。
- **HTML 缓存头（`server.html_cache_control`）**：注入后同一份壳可能因路由而异，不能再让中间层
  盲缓存。**只管 HTML**（js/css/图片等资源不受影响，其长缓存仍交前置反代）；动态 handler 的
  `cache_control` 优先于本项；两项都没有 = 不加头（与旧版逐字节一致）。**可独立使用**——只想给
  SPA 壳挂 `no-cache` 而不做注入时，单配本键即生效（三键彼此独立）。
- **部署期常量读口（顶层 `vars:` 段 + JS `vars.get(name)`）**：`WEB_URL` 这类「换域名即变」的
  常量不必再编译进产物。**同步**读（装配期冻结表，无 IO，同 `plugins()`）；**fail-closed**——只有
  本段声明的键可读，其余恒 `null`，平台**没有**「读任意 OS env / 任意 config 键」的通道（旧的
  三层 env 叠加已删，单文件 config 是唯一真相源；`db:` 的 DSN、`server.public_key_path` 等敏感面
  因此不可能经此泄漏到 JS）。值按 YAML **标量**文本成串（`PORT: 3000` → `"3000"`），嵌套 map/list
  解析期报错。落点：`src/config.rs`、`src/bridge/vars.rs`（新 op）、`src/bridge/mod.rs`
  （`StableState.vars` / `Extras.vars`）、`src/bridge/bootstrap.js`、`oj/src/app.rs`、`sample/global.d.ts`。

**修复（文档）**

- **`api-manual.md` 的 `app_path` 行自 v0.1.20 起就是错的**：写「无 SPA 回退/Range/ETag」，而
  `server.app_spa_fallback` 在 v0.1.20 就落地了。下游这份 PR 文档正是引用这条口径推出「平台连深链
  回落都没有」的结论——本轮把四个静态键（`app_spa_fallback`/`html_meta`/`html_meta_handler`/
  `html_cache_control`）补进 server 键表与已知限制表，并在 `scenarios.md` 场景 2 加「按路由注入
  title/OG」的可照抄链路（静态 JSON + 动态 handler + `curl` 验收）。`vars` 进全局章；`SKILL.md`
  陷阱速查加五条（深链 404 / 注入是替换 / 派发恒匿名的租户取数姿势 / 生产反代直出时注入不生效 /
  `vars.get` 恒 null）。**同时显式写明部署形态前提**：注入只在 oj 自己送静态文件时生效，生产由
  nginx/Caddy/CDN 直出 SPA 的部署要么改走 oj 托管，要么在反代层做同样的事——否则读者会
  over-claim「平台已解锁生产 SEO」。
- **同一条错口径还散在 `user-manual.md`（已知限制清单）与 `ops-manual.md`（静态 404 排障行）**：
  两处一并订正（前者补 SPA 回落 + per-route meta + HTML 缓存头的现状，后者把「无 SPA 回退」
  改成「未开 `server.app_spa_fallback`」）。这两条是**下游文档站同步**时才暴露出来的——说明
  「订正一处口径」必须全仓 `grep` 同义表述，不能只看被引用的那一行。

**测试**

- `server`：`html_meta_handler_overrides_static_and_sets_cache_control`（打底+覆盖合并、**壳里旧
  title 被替换且只剩一个 title**、per-route 缓存头、`code != 0` fail-open、无静态 JSON 时动态单独
  生效）、`html_cache_control_alone_still_applies`（只配缓存头也生效、资源不受影响）、
  `html_meta_handler_off_is_byte_identical`，外加注入器单测四条（替换壳 title / 同名 meta 与
  canonical 去重且不误伤 `data-name=` / head 里 `<script>` 内容不被摘 / 非 ASCII 前文不错位不 panic /
  无 `</head>` 与空表零副作用）；既有 `html_meta_*` 用例补「无缓存头」的向后兼容断言。
- 根 crate：`bridge::vars`（声明键可读 / 未声明恒 null / 空串与未声明可区分 / 同步值）、
  `config::tests::vars_section_reads_scalars_and_rejects_nested`。
- `oj`：`validate_html_meta_handler` 单测（命中含尾斜杠归一 / 未命中 / 只有 POST / 非法路径 / 未配）
  与 e2e `html_meta_handler_injects_per_route_tags_end_to_end`（真装配 + 真静态兜底 + `Accept: text/html`
  深链注入 + 旧 title 被替换 + 缓存头 + API 前缀 404 不被吞）。
- 双路专家评审（开发侧 + 架构侧）抓出并已处置：注入只追加不替换（功能空转）、只配
  `html_cache_control` 被早退吞掉、租户头透传给无守卫派发（越权读面）、`to_lowercase()` 索引
  错位、`cache_control` 类型错连坐整份 meta。

## v0.1.24（2026-09-19）

> 版本分界按仓库约定落在 `oj/Cargo.toml` 的递增提交上（本版 `0.1.23 → 0.1.24`）。发布点标签：
> **`v0.1.24`**（annotated）。上一版：`v0.1.23` → `039b314`（含双专家评审处置）。
>
> 本版是**清账版**：清掉 v0.1.22 登记的五条已知债（PG 语句缓存分键 / u64 全链路 / 数值型
> `tenant_id` 列 / `db.nextSeq` / MySQL 真库验证），并含**双路专家评审**（架构侧 + 开发侧）的
> 逐条处置——其中两条是评审抓出的真问题（MySQL 类型化行解码的静默 `null` 回归、
> `db.nextSeq` 建表缓存串键）。

**清账：v0.1.22「已知债 / 另案登记」五条**

设计与逐条证据见 `docs/superpowers/specs/2026-09-19-debt-clearing-v0.1.22-design.md`。

1. **PG 语句缓存 × 混合参数类型（债①）——已修**。根因复核：sqlx 的语句缓存 key **只是 SQL
   文本**（`statement_cache.rs` 的 `LruCache<String,_>`），PG 执行路径**无条件查缓存**并把旧的
   `param OIDs` 复用到本次 Bind → 同文本换参数 Rust 类型即协议级错误（真库实测
   `insufficient data left in message`）。修法：**按参数形态分缓存键**——PG 插件（`shape_tag`，
   4 个执行点）给 SQL **前置**块注释 `/*oj:<形态>*/`（形态字母表 `t/i/f/b/m/u`；必须前置，
   后置会被 PG 判多语句或被 `--` 注释吞掉），并给 PG 连接补
   `statement-cache-capacity=512`（分键后条目数 ×形态数，防 LRU 抖动触发 Close+Sync 往返）。
   **MySQL 不动**：复核其每次 execute 都重发参数类型（`new_params_bound_flag=1`），病不在此。
   验收：env-gated 真库用例 `real_postgres_same_sql_text_mixed_param_shapes`（改前必红 → 现绿，
   含池路径/tx 路径/缓存条目数断言）。
2. **u64 / `BIGINT UNSIGNED` 全链路（债②）——已修**。新增线形状 `{"$oj$u64":"<十进制>"}`
   （`oj-plugin-ffi::jsint`，**不 bump ABI**，但**插件须与宿主同批重建**）与 JS 全局
   `toUBigInt(v)`（`[0, 2^64-1]`，越界 RangeError）；`toBigInt` 对越 i64 的 bigint 改为明确报错
   并指路 `toUBigInt`。MySQL 插件迁到 **typed 路径**（`Pooled` 枚举：`mysql://` → `sqlx::MySql`，
   离线测试仍走 `Any`+sqlite 保 CI 覆盖），行解码改为**固定安全顺序**
   `u64 → i64 → bool → f64 → String → bytes`（`bool::compatible`/`f64::compatible` 都接受整型，
   顺序反了会把 BIGINT 读成 bool）；**读侧不再回绕成负数**。PG/SQLite 对 `$oj$u64` **明确拒绝**
   （bigint 就是 i64）。顺带修一处既有漏洞：`toSQL().params` 的超界整数改为回吐 marker
   （此前被出口护栏降成字符串 → 用户照文档「回放 params」必失败）。
   **顺带修真实缺口**：MySQL 8 默认 `caching_sha2_password`，明文连接需 sqlx 的 `mysql-rsa`
   feature——缺它插件**连不上任何 stock MySQL 8**（本机 8.4 实测报
   `RSA auth backend disabled`），已补。
   验收：`real_mysql_unsigned_bigint_roundtrips_as_u64`（`u64::MAX` 与 `i64::MAX+1` 精确往返）。
3. **数值型 `tenant_id` 列（债③）——已从「不支持」变为支持**。列类型从 schema.yaml plumb 到
   `SchemaRegistry`（`ColumnType`，旧构造器默认 `Unknown` = 旧行为）；`apply_tenant` 按列类型
   生成绑定值（text/Unknown → 字符串；integer/bigint → 数值，超 i64 用 `$oj$u64`；非十进制租户头
   → 指名报错），insert/update 的等值判定改走 `guard::param_is_tenant`（字符串/数字/i64 标记/
   u64 标记四形态），join 的 ON 条件同型。**新增声明期 fail-fast**：`tenant_id` 列类型 ∉
   {text,integer,bigint} → 启动报错（数值列上的 `bigint = text` 不再等到运行期）。
4. **内建序列分配原语（债④）——已做**：`db.nextSeq(name)`（`DBInstance` 与 `db.tx` 内均可）。
   平台表 `_oj_sequences(name, v)` 首次使用自动建（不经模块 schema/迁移）；取号**单语句原子**：
   PG/SQLite `insert … on conflict(name) do update set v = v+1 returning v`；MySQL
   `insert … values (?, last_insert_id(1)) on duplicate key update v = last_insert_id(v+1)`
   再 `select last_insert_id()`（必须同连接 → 无活跃事务时宿主用一次短事务）。返回值过 `jsnum`
   规则（≤2^53-1 给 number，超出给十进制字符串）。**这是 `select max(id)+1` 竞态的终态**。
   验收：离线 sqlite（稠密/并发/名称校验/事务搭车）+ PG 真库 20 并发（断言恰为 1..20）
   + MySQL 真库（顺序 1..3 + 12 并发无丢失更新）。
5. **MySQL 侧真库验证（债⑤）——已执行**。「本机拉不到镜像」的前提已消失：用 macOS `container`
   CLI 起 `mysql:8.4`（4C/1G，专用库 `oj_test`），MySQL 插件的全部 env-gated 用例首次实跑并全绿
   （roundtrip / i64 marker / u64 unsigned / 序列原子性）。同批实跑：PG 18 全绿、Redis 全绿。
   **未跑**：Kafka（9092 未起）、S3（poc-minio 缺预建桶与凭据，需 `mc mb` 先建
   `oj-test` 桶）、RabbitMQ（`guest` 仅 loopback，`poc` 用户需在容器内自建；本轮未做）。

**兼容性 / 行为变更（升级前请核对）**

1. **`toSQL().params` 的超界整数由「十进制字符串」改回 **marker**（可重放）**：此前该值被出口
   护栏降成字符串，导致文档教的「`db.query(toSQL().sql, ...toSQL().params)` 回放」必然失败
   （`bigint = text`）。现在 `>2^53-1` 的整数以 `{"$oj$i64":…}` / `{"$oj$u64":…}` 形式出现——
   比较 params 文本的代码需留意。
2. **`tenant_id` 非法列类型由「运行期 PG 报错」变为「启动期报错」**：`tenant_id` 只能是
   text/integer/bigint（`double`/`boolean`/`blob` 直接 fail-fast）。
3. **MySQL 行 JSON 形状随 typed 迁移改变**：整数列统一给 number（Any 时代部分类型落到字符串/
   字节）；`BIGINT UNSIGNED > i64::MAX` 由**回绕成负数**改为精确值（出口护栏再把 `>2^53-1`
   降成十进制字符串）。
4. **`toBigInt` 对越 i64 的 bigint 由「静默返回」改为明确报错**（指路 `toUBigInt`）。
5. **PG 实际执行的 SQL 文本带 `/*oj:<形态>*/` 前缀**（DBA 视角可见；`toSQL()` 不含）。
6. **宿主与第一方插件必须同批重建**：`$oj$u64` 是源码级共享的线形状，不 bump ABI，但旧插件会把
   新标记串化成文本。**混版本不受支持**（复现门槛低，见下方挂账的线形状门禁）。
7. **核心 crate 的 `[dev-dependencies]` 增 sqlx pg/mysql 驱动**（仅测试构建；core 级真库用例用）。
8. **MySQL 读侧的列类型边界（本批定稿）**：**可读** = 整数家族（含 `BIGINT UNSIGNED` → u64）、
   文本家族（`TEXT` 在 MySQL 协议里就是 `Blob` + 非 BINARY collation）、二进制、`FLOAT`/`DOUBLE`；
   **不可读** = `DECIMAL`/`NEWDECIMAL`、`DATE`/`TIME`/`DATETIME`/`TIMESTAMP`/`YEAR`、`JSON`、
   `BIT`、`GEOMETRY` → **报错**（点名列名 + MySQL 类型 + 指路 `cast(x as char)`），**绝不静默
   `null`**。对照 v0.1.23（全程 `sqlx::Any`）：这些类型当时同样读不出来，但错误是 sqlx 的
   `AnyDriverError`（不点名列）；且 `TINYINT`/`BOOLEAN` 当时**直接报错**，现在按整数读出 **`1`/`0`**
   （`BOOLEAN` 是 `TINYINT(1)` 的别名——**不是** `true`/`false`，本批无类型长度元数据可区分）。
9. **数值型 `tenant_id` 列在 `tenant.sql_guard: warn` 下也会硬失败**：租户头不是十进制整数时
   `tenant_value` 直接 `Err`（warn 模式只放行「无法判定」的情形，不放行「判定为不匹配」）；
   `text` 列的旧行为不变。注意这与「warn = 只告警」的直觉不同。
10. **`update({tenant_id: …})` 的等值判定改走 `param_is_tenant`**：text 列 + 数字租户头
    （如租户 `"7"`、字段写 `7`）由**拒绝**变为**放行**（放宽；两者语义等价）。

**新登记债务（清账过程中发现）**

- **deno_core op 驱动在并发等待时 `RefCell already borrowed` → abort 进程（既有，非本次引入）**：
  触发条件至少两种——① JS 侧同时发起的 op 数**超过 sqlx 池上限**（默认 10）；
  ② **在 JS 里 `await` 之后再发起 op**。复现（真库，非推测）：核心 accessor 连 PG 后
  `Promise.all` 发 16 个 `db.query("select 1")` → `op_driver/futures_unordered_driver.rs:309`
  panic 且 `panic in a function that cannot unwind` → SIGABRT（**整个进程挂掉，不只是该请求失败**）。
  与本次新增的 `db.nextSeq` 无关（`db.query` 同样复现）；10 并发以内、单轮发起时正常。
  本轮的 `db.nextSeq` 真库并发用例因此改由**插件层**驱动（`plugins/oj-db-*`），core 侧只留
  ≤8 并发的离线用例。**需专项处理**（要么在 op 包装层串行化/限流，要么查 deno_core 0.411 的
  op 驱动用法）。

- **线形状版本门禁缺失（架构评审 P1-1，本轮只登记）**：`$oj$u64` 这类跨边界线形状没有独立版本号，
  `HOST_FINGERPRINT` 不含它、且指纹不符**只告警不 fail**（`src/bridge/plugin_loader.rs`）→
  「宿主换新、插件留旧」不会被拦。建议后续引入单调递增的 `WIRE_VERSION`（可塞进 descriptor 字符串
  字段以免 bump repr(C)）并对它做**硬门禁**；本轮以文档纪律（§兼容性第 6 条 + `plugin-architecture.md`）
  替代，混版本明确不受支持。**本轮已做的最小缓解**：`oj-plugin-ffi` 版本 `0.1.0 → 0.1.1`
  （`HOST_FINGERPRINT` 含该版本号）——旧插件（用 0.1.0 构建）在新宿主上至少会打一条
  `fingerprint mismatch` 告警，把「静默混版本」变成可见信号。
- **MySQL 非整数/非文本列的读出（原 R3 的一部分，本轮只登记）**：`DECIMAL`/`JSON`/时间/`BIT`/
  `GEOMETRY` 目前**报错而非解码**（见 §兼容性第 8 条）。彻底修需要按 `MySqlTypeInfo` 做显式分派表
  （每种 MySQL 类型的期望 JSON 形状：`DECIMAL` → 十进制字符串、`JSON` → 对象、时间 → 字符串…），
  属独立设计，本轮先保证「不静默错值」。
- **单连接 accessor 在活跃事务期间池上发 DDL 会等锁超时（既有性质）**：`sqlite`（`max_connections(1)`，
  见 `accessor_sqlx.rs`）上，`db.nextSeq` **首次**在 `db.tx` 内使用会挂住——因为 `ensure_seq_once`
  的 DDL 必须走池，而池的唯一连接被调用方事务持有。PG/MySQL（池 ≥2）无此问题。这是 1 连接
  accessor 的通用性质（任何「事务内还去池上取连接」的路径都一样），非 `nextSeq` 引入；
  登记备查，未修。
- **真库验收不在 CI（架构评审 P1-3，本轮只登记）**：本批的跨方言正确性证据全部来自
  env-gated 用例，而 env 未设时**静默 pass**、CI 无 service 容器也不设 `OJ_TEST_*` → 门禁恒绿。
  建议后续加一个起 PG+MySQL service 容器的 job，并引入 `OJ_TEST_REQUIRE=1`（该模式下缺 env 即失败，
  防「专用 job 里变量名写错→依然绿」）。**开发侧评审补充的具体缺口**：`next_seq_first_use_inside_tx_on_real_db`
  是「事务内首次取号不毒化事务」（P1-2 修复）的**唯一**守卫，而 sqlite 没有 aborted-tx 语义、
  假实现更没有 → 该修复在 CI 上实际**无覆盖**。

**测试面变更**

- 核心 crate 的 `[dev-dependencies]` 增 `sqlx` 的 `postgres` / `mysql` / `mysql-rsa` 特征
  （**仅测试构建**）：env-gated 真库用例需要具体驱动（生产路径的 PG/MySQL 仍由 `oj-db-*` 插件承载）。
- MySQL 插件保留 Any+sqlite 的离线全路径用例（CI 无 MySQL 时仍有覆盖），新增 typed 路径的
  env-gated 用例。

**修复（文档）**

- `docs/devkit/scenarios.md` / `docs/devkit/api-manual.md`：匿名路径迁移 WARN 的**对外文案与
  代码对齐**（`3060da5`，v0.1.23 发布后复校发现，故按「不改写已发布标签」的约定进本节）：
  ① 「常见坑」里 WARN 触发条件补上「只可能来自 `auth.anonymous_paths`」与「确实丢面」；
  ② 引用的装配期报错文案订正为 `标了 one_layer，但末段不是 "*"`（原文案已过时）；
  ③ 新增「对象形态键名拼错（`one_layr`）会报错并指到出错条目的行号与下标」一行；
  ④ 场景索引注明 v0.1.20 收紧**仅 auth 侧**；⑤ OIDC 走读段补全为「两条列表各三条路径 +
  auth 的 `/idp/*` 标 `one_layer`」。纯文档改动、无代码变更；devkit 发布产物 `bin/devkit`
  已随之同步（`cargo xtask build`）。
- **对外文档 `docs/devkit/` 按本版用户可见变更逐条收口**（`218b8a9`）——按「devkit 随版本升级
  同步」的要求，逐条列出本版用户可见变更后核对四件，补齐如下**真漏项**（①–③ 为
  `api-manual.md` 新增章节/条目，④ 为 `SKILL.md` / `scenarios.md` 补齐，⑤ 为 `README.md`
  索引与流程）：
  ① `api-manual.md` §8 新增 **`tenant_id` 列类型**（白名单 `text|integer|bigint` 与
  server / `oj build` / `oj migrate` 三处 fail-fast、按列类型绑值、insert/update 四种形态），
  并点明**数值列上租户头非十进制时 `sql_guard: warn` 也硬失败**；
  ② `api-manual.md` §6 新增 **`toSQL().params` 的超界整数是 marker**（`$oj$i64`/`$oj$u64`）——
  此前被降成字符串，用户照文档「回放 params」必然失败；
  ③ `api-manual.md` §12 新增 **「PostgreSQL 语句缓存（DBA 视角）」**——`/*oj:<形态>*/` 前缀在
  `pg_stat_activity` / PG 日志 / `EXPLAIN` 里可见（勿误判为被篡改）、`toSQL()` 不含该前缀、
  `statement-cache-capacity=512` 的由来、MySQL/SQLite 为何不打签名；
  ④ MySQL 读侧列类型边界（`DECIMAL`/JSON/时间/`BIT`/`GEOMETRY` 报错而非静默 `null`、
  `BOOLEAN` 读出 `1`/`0`）**补齐到 `SKILL.md` 陷阱速查与 `scenarios.md` 场景 7**（此前只在
  `api-manual.md`）；⑤ `README.md` 的 api-manual 索引行补本版亮点并新增「版本同步要求」小节。
  **同时把该要求固化为流程**（否则下次升级仍会漏）：`CHANGELOG.md` 顶部新增「版本分界提交的
  固定动作」四条、`docs/devkit/README.md` 新增「版本同步要求」。`bin/devkit/` 已归置，
  与 `docs/devkit/` 四件逐一 diff 一致（`cargo xtask build`；xtask devkit 契约用例 7/7 绿）。
  纯文档改动、无代码与行为变更。
- **变更日志文件由 `CHANGELIST.md` 更名为 `CHANGELOG.md`**：统一回仓库**原本**的命名——`docs/plans/`
  与 `docs/superpowers/` 下的任务书与设计稿一直写的就是 `CHANGELOG.md`（如 mail 计划的
  「Modify: … `CHANGELOG.md`」、tenant-sql-guard 计划的「Modify: `CHANGELOG.md`（Unreleased
  条目）」、ws-frame-pool 计划的「Modify: `CHANGELOG.md`（v0.1.10 段）」），两套名字并存属历史漂移。
  本次把文件本身（标题 `# CHANGELOG`）与仓库内全部引用（含 `src/`·`oj/`·`plugins/`·`tools/`
  的代码注释）一并改名——除本条目对旧名的记述外，`git grep CHANGELIST` 已无残留。
  **注意**：外部若按文件名引用（文档链接、书签、脚本）需同步改名；文件内容、分组惯例与
  「`oj/Cargo.toml` 版本递增提交即版本分界」的约定**均不变**。纯改名，无代码与行为变更。

## v0.1.23（2026-09-19）

下游 U39：`anonymous_paths` 的 v0.1.20 迁移 WARN **无法消音**。尾 `/*` 是四形态中的合法形态
（尾段动态时只能用 `/*`；改 `**` 反而扩面——`**` 含零层与任意深），但旧实现「凡尾 `/*` 即
告警」，这类条目每次启动都被点名，且没有任何配置手段让它退出聚合。本版三处改动合起来治：
**订正提示的适用面**（只 auth）+ **按真实影响面判定**（默认静音噪音）+ **条目级显式确认**
（保留人工逃生门）。设计、证据与双专家评审逐条处置见
`docs/superpowers/specs/2026-09-19-v0.1.23-anon-path-warn-design.md`。

**订正（v0.1.20 兼容性条目的措辞）**

- **v0.1.20 的「尾 `/*` 任意深度 → 严格一层」收紧只发生在 oj-auth 侧**。`tenant.anonymous_paths`
  自引入起就是严格一层：`git show v0.1.19:server/src/lib.rs` 的 `path_matches` 即
  `!rest[1..].contains('/')`，且 v0.1.19 的租户豁免（同文件 `:364`）走的就是它。v0.1.20 那条
  兼容性说明把两条列表并列，读起来像租户也收紧过——本版在原文加了订正注，并且**迁移 WARN
  只再对 `auth.anonymous_paths` 生效**（对租户条目说「收回了面」是伪前提，也解释了为何
  下游实测里那几条 tenant 告警怎么调都"消不掉"）。

**行为变更（启动日志，需知晓）**

- **迁移 WARN 只针对 `auth.anonymous_paths` + 按影响面判定**，两个条件**同时成立**才告警
  （`oj/src/app.rs` 的 `warn_legacy_tail_wildcards` / `migration_warn_entries`）：
  1. 条目是**旧式前缀形态**——只有尾段那一个 `*`、其余段全字面。旧 oj-auth 实现是
     `strip_suffix("/*")` + `starts_with`（尾 `*` = 任意深度），只有这种形态当时能命中真实
     请求；**含中段 `*` 的结构条目**（`/public/anchor/*/issues/*`）那时根本匹配不上，只能
     诞生于 v0.1.20 的四形态语义，即刻意写出的形状——对它们提「改 `**`」是错的。
  2. 该条目**确实丢了面**——存在一条已注册路由比严格一层更深（judged 段级：`tail_entry_loses_coverage`
     把路由 pattern 归一去 base 的视图后，逐段对拍「head + ≥2 段」是否可达；`**` 只多出的
     **零层**（裸 head）在旧语义下同样没覆盖，不算丢面）。
  - 实测校准（上一轮用本版前的二进制跑下游真实 config 的启动日志）：旧实现点名
    **9 条 tenant + 6 条 auth**；加形态条件后收敛为 **4 条 tenant + 1 条 auth**（U39 抱怨的
    结构条目全部静默）；再加「只 auth 参与」后 **tenant 侧归零**。下游套件本轮未复跑
    （该仓只读），auth 侧余下条目属真·旧前缀（`/public/assets/v2/anchor/*` 一类），
    需要时在那边跑一次 `oj test` 即可看到当前清单。
  - 调用点从装配早期（原 `:520`）**后移到路由表建好之后**，故 WARN 在启动日志里位置变晚
    （在 `module ...` 行与路由清单之后）。
  - 只按「已注册路由」判是充分的：静态托管与 `/blob` 都在鉴权前直接返回，不经匿名匹配
    （`server/src/lib.rs`，该处已补**互指注释**：改动提前返回的顺序/让它们咨询匿名表时
    必须同步本判定）。

**特性**

- **`anonymous_paths` 支持条目对象形态**（tenant / auth 同形）：除字符串简写外可写
  `- { path: "/auth/oidc/*", one_layer: true }`。`one_layer: true` = 显式声明「这一层是有意的」，
  **永久退出迁移 WARN**（含影响面判定为真的情形；对 tenant 列表是备注——那里不告警）。
  - **手写 `Deserialize`（不用 `#[serde(untagged)]`）**：untagged 无法 `deny_unknown_fields`，
    `one_layr: true` 会被**静默**解析成 `one_layer=false`（用户以为已消音而实际没有），
    报错还只给「did not match any variant」且位置指向**列表首元素**。现在只认 `path` 与
    `one_layer` 两个键：未知键 / 缺 `path` / 类型错都给出人话报错。
  - 消费侧统一归一为路径字符串（`config::anon_paths()`）：server 的 `Pipeline.tenant_anon` 与
    oj-auth 插件 cfg JSON 都只吃 `Vec<String>`，**插件侧零改动、ABI 保持 8**。
  - **装配期 fail-fast**（`config::validate_anon_paths()`）：`one_layer` 标在末段不是 `*` 的
    条目上直接报错。判据用**段级**口径（与匹配层「忽略空段」一致：`/idp/*/` 合法），
    与迁移 WARN 侧的裸后缀口径**有意不同**（那边对齐的是 v0.1.19 `strip_suffix("/*")` 的历史语义）。

**修复**

- **`oj build` 读配置失败改为出声**（`oj/src/build_cmd.rs` 的 `sql_guard_of_config` /
  `tasks_dir_of`）：此前静默回落 `sql_guard=off` + `tasks` 目录——`sql_guard` 非 Off 的项目
  会因此**静默关掉** `S*` 检查里的 tenant 声明校验（CI 门禁失效）。对象形态新增了一类
  「很容易写错、写错就是整份配置解析失败」的输入，触发面被放大，故本次补上 warn。
- **影响面判据由「模式对拍模式」改为段级判定**：原实现把条目与路由视图都送进
  `server::path_matches`，而路由视图自身可能含 `*`/`**`（`{param}` / `{*rest}` 归一而来），
  pattern-vs-pattern 会**漏报**——`/file/*` 撞上 catch-all 路由 `/file/{*path}`（视图
  `/file/**`）时静默，`/zzz/*` 撞上带参路由 `/v1/api/{x}/detail/sub` 时也静默，而两者都
  真的丢了面。

**文档**

- `docs/superpowers/specs/2026-09-19-v0.1.23-anon-path-warn-design.md`（新增）：本版设计与
  **双专家评审逐条处置**（开发侧 + 架构侧并行只读评审；已采纳 11 条 / 未采纳 4 条附理由），
  含实读证据（v0.1.19 两侧旧实现源码）与实跑验证（样例静音、未知键报错位置、fail-fast）。
- `docs/devkit/`（对外发行）：`api-manual.md` 匿名路径段改写（适用面＝仅 auth、影响面判定、
  `one_layer` 形态、对象形态只认两个键）；`scenarios.md` 场景 5 ② 改标题与正文为「只需检查
  `auth.anonymous_paths`」并补两个反例（仅差零层不告警、结构条目不告警）；`SKILL.md` 陷阱行同步。
- `docs/modules/02-config.md`：§4 校验表补 `oj build` 出声一条 + 调用点改为按函数名引用
  （原先写死的行号已漂移）；§4.1 改写为「WARN 只 auth + 两个条件 + 手写 Deserialize」。
  `docs/modules/03-server-http.md` 的通配语义段同步（收紧只在 auth、WARN 两条件、静态/blob
  不经匿名匹配）。
- `docs/tenant-guide.md`：v0.1.20 变更块限定到 auth 侧，明确租户列表不参与告警。
- `docs/oidc-integration.md` / `docs/oidc-implementation.md`：收紧范围限定 auth；补「本文
  `/idp/**` 与 sample 的 `/idp/* + one_layer` 是等价两种窄面」的互指；§8 清单措辞对齐。
- `sample/config.yaml` / `sample/config.docker.yaml`：`one_layer` 挪到 **auth** 的 `/idp/*`
  （租户侧不再需要），注释写清「租户侧自始严格一层、不参与告警」；`sample/README.md` 同步。

**测试**

- `src/config.rs`：两形态解析、归一化、段级 fail-fast、**未知键/缺 `path`/类型错报错**
  （评审 P2-3/P2-4 的钉子），共 4 条新用例。
- `oj/src/app.rs`：`anon_view_of_route`（剥 base、参数段归一）/ `is_legacy_prefix_shape` /
  `tail_entry_loses_coverage`（含评审反例：catch-all 视图 `**`、带参视图 `/*/detail/sub`
  必须告警；仅差零层的模块根路由**不**告警）/ `legacy_entries`（直接打被测函数，不复刻过滤链）/
  `migration_warn_entries`（只 auth 参与），共 5 条新用例。
- `oj/tests/oidc_e2e.rs`：匿名列表用对象形态，端到端覆盖条目解析 → 装配 → 插件 cfg 链路。
- `oj/tests/sample_config.rs`（新增）：**发行样例**必须可解析且过 `validate_anon_paths`，
  并钉住「auth 的 `/idp/*` 带 `one_layer`、tenant 的 `/idp/*` 不带」——样例 YAML 写错的
  暴露面只在装配期，没有本用例只能靠人肉跑 server 才发现。

## v0.1.22（2026-09-19）

修掉「DB 的 64 位整数值跨 JS 边界」的三重缺陷：**读侧必然 500**、**写侧静默精度丢失（假碰撞）**、
**PG 上字符串写法完全不通**。下游 U38（生产 PG 实测：`Number(max(id))+1` 坍缩 → 主键 dup 500）
即此链条。设计与证据手册见新增的 `docs/numeric-limits.md`。

**行为变更（读侧，需复查存量代码）**

- **i64 超出 JS 安全整数范围（`|v| > 2^53-1`，雪花 id 常态）时，读值由 v8 `BigInt` 改为
  十进制字符串**。旧行为下任何含此类值的 `json.ok(rows)` 都直接 500
  （`TypeError: Do not know how to serialize a BigInt`），故**无兼容性风险**（无人能依赖一个
  必然失败的行为）；但改过 `typeof id === "number"` 判断的代码需复查。
  阈值与 serde_v8 的 `MAX_SAFE_INTEGER` **逐字一致**（`(1<<53)-1`：写在 `2^53` 上会漏转 `2^53` 本身）。
  安全范围内的整数、REAL/DOUBLE 的 f64、TEXT 一律不变。`Json`/`Row` 类型无需改动（本就含 string）。

**特性**

- **新增两个 JS 全局：`toBigInt(v)` / `toDouble(v)`**（`bootstrap.js`；三个 JsRuntime 入口
  共用 `bridge_ext`，故 HTTP 池 / 任务池 / `oj test` 都可用）。**不做 `toFloat`**——JS 的
  `Number` 就是 f64，没有独立的 f32 语义。
  - `toBigInt`：十进制串 / 安全范围内的 number / bigint → `bigint`，**fail-loud**：已坍缩的
    number（`Number("<大整数串>")` 的产物，任何 `|v| > 2^53-1` 的 f64 都不是 safe integer）、
    `1.5`、`"007"`、`"+1"`、超 i64 等一律抛错并给出指引。这是 U38 陷阱在**调用点**的捕手。
  - `toDouble`：number / 数字串（含科学计数法）/ bigint → `number`，**显式接受精度丢失**。
- **写侧大整数通道**：`toBigInt()` 的返回值是真 `BigInt`（U38 范式需要 `+1n` 精确算术），
  跨 op 时由 bootstrap 的参数包装层递归编码为保留形状 `{"$oj$i64":"<十进制>"}`
  （serde_v8 的 `ValueType::BigInt` 直接 `UnsupportedType`，且其 magic/transl8 trait 是
  `pub(crate)`，外部无法自定义），宿主/插件在绑定参数时解码为 `i64`。
  解码 `marker_i64` 落在共享契约 crate `oj-plugin-ffi::jsint`（**不 bump ABI**），四处复用：
  sqlite accessor / oj-db-postgres / oj-db-mysql 的 `bind_value` 与构造器的 `to_qv`
  （必须在 `other => to_string()` 之前，否则标记被串化成文本）。严格识别（单键对象 + 规范
  十进制 + i64 内），畸形标记按普通值处理。
  - **实测依据**：PG 拒绝字符串参数写 bigint 列（`column "id" is of type bigint but expression
    is of type text`）与 `where bigint = text`；`i64` 参数则精确往返。故「字符串=文本意图、
    BigInt=整数意图」，平台不做启发式（避免误伤 TEXT 列里的长数字串）。
- **bigint 容忍面**：`json.ok` / `json.raw` / `json.fail` 的 data / `log` 结构化字段 /
  `mail.*` / 构造器 `toJSON()`/`fromJSON()`/子查询快照容器 —— 统一走新的 `ojStringify`
  （`JSON.stringify` + bigint replacer，输出十进制字符串）。其中 `json.fail` 的 data 由
  `#[serde] Value` 改为 JS 侧预序列化 + `#[string]`（原形态收到 BigInt 会 500）。
  `es.search` 响应同样过一遍读侧护栏（ES 的 `long` 字段同病）。
  快照类 API（`toJSON`/子查询嵌入）另有 `encodeSnapshot`（JSON 往返 + bigint 标记），
  以保留 `Date → ISO 串` 等原 JSON 语义——参数编码器 `encodeParams` 对带 `toJSON` 的对象
  同样遵循 JSON 语义（否则 `Date` 会被压成 `{}`）。二进制参数（`Uint8Array`/`ArrayBuffer`）
  显式报 `TypeError`（改动前为 serde_v8 类型错，行为一致、消息更清晰）。
- **读侧护栏补齐两处出口**（评审发现）：`jwt.verify` 的 **claims 外部可控**（雪花量级的数值
  声明会让 `json.ok(claims)` 500）与 `mail.result` 的结果体。`jsnum.rs` 模块注释给出
  **op 出口覆盖清单**（已覆盖 6 处 + 有意不覆盖 4 类及理由），供后续新增 op 时对账。
- **租户守卫接受三种等值形态的租户 id**：字符串 / 数字 / 大整数标记
  （`param_is_tenant`）。此前只认字符串，雪花租户 id 用 `toBigInt()` 传会被
  `sql_guard: deny` 误拒（`params must include current tenant id`）。`mentions` 要求不变。

**修复**

- **env-gated 真库用例不可重跑**（既有）：`oj-db-postgres` / `oj-db-mysql` 的
  `real_*_roundtrip_via_vtable` 只 `create table if not exists` + 插入固定 id，上一次运行
  的残留行会让**重跑撞主键**（本机第二次跑 PG 用例时暴露）。两处补 `drop table if exists`
  清场，用例恢复幂等（PG 已实测连续两次绿）。
- **`value_to_json` 的 u64 回绕**：`Qv::BigUnsigned(Some(u)) => Value::from(u as i64)`
  在 `u > i64::MAX` 时静默变成负数 → 改为 u64 直出（超界部分由读侧护栏降为十进制字符串）。
- **Windows 门禁编译失败：v0.1.20 新用例误用 unix-only 辅助函数**（本次 CI 暴露）：`oj/tests/e2e.rs`
  的 `test_db_override_builds_schema_on_test_db_not_dev` 及其 `has_table` 助手三处直接调用
  `#[cfg(unix)] fn fwd`（该 cfg 正是 v0.1.19 为消 Windows dead_code 告警加的），Windows 上退化为
  「cannot find function `fwd`」→ `oj` e2e 目标编译失败。三处 DSN 一律改走
  `oj_plugin_ffi::path_util::sqlite_file_dsn`（与 `fwd` 自带文档的红线一致：DSN 不走裸 replace）。
  复核方法：把全仓 `#[cfg(...)]` 里的 `unix` 逐处置换成 `windows` 后 `cargo check --workspace
  --all-targets`——等价于「unix-only 项全部缺席」的 Windows 形态，结果零 error（`fwd` 是唯一一处，
  `logging.rs` 的 `cfg(all(test, unix))` / `serve_cmd.rs` 的 `daemonize`·`term` 均有 `not(unix)`
  对偶分支）。
- **CI：三平台矩阵「一红全跑」的资源成本**（`.github/workflows/plugin-matrix.yml` / `release.yml`）。
  `plugin-matrix.yml` 新增派发输入 `platforms`（`all`/`linux`/`macos`/`windows`，逗号分隔）与
  `shared_jobs`（`false` = 再跳过 fmt+clippy、sample L1/L2 两个平台无关 job），由新增的 `select`
  job 生成动态 `matrix.include`——修 Windows 就只生 Windows 那条腿，另两条**根本不生成作业**；
  另配 workflow 级 concurrency（group = `ref` + 平台选择，`cancel-in-progress`）取消被取代的旧矩阵。
  两个 workflow 均加 `actions/cache`（只缓 crate 源码/索引与 rusty_v8 预编译库；**不**缓存
  `target/`——本仓 release target 实测 12G+，三平台相加超 GitHub 每仓 10G 上限会互相 LRU 挤出）
  与各 job `timeout-minutes`（挂死不再默认烧满 6h）。`release.yml` 保持三平台全跑（发行物必须齐全），
  单平台出错靠 `fail-fast: false` + 缓存支持「Re-run failed jobs」只重跑那一条腿。
- devkit 顺带订正：`oj test` 旗标表补 `--db` / `--anonymous`（v0.1.20 漏同步）、
  已知限制表「静态站点无 SPA 回退」改为「SPA 回落需显式开 `server.app_spa_fallback`」。

**文档**

- 新增 **`docs/numeric-limits.md`**（专题手册：契约与阈值表、`toBigInt`/`toDouble` 接受-拒绝
  矩阵、绑定类型规则、U38 范式与真实数字、代价与边界、**存量代码自查清单（含 grep）**、
  排障表、**双专家评审意见与逐条处置**）。
- devkit（发行交付物）：`api-manual.md` §6 新增「大整数与 i64」小节（含保留键红线）+ 总表行、
  §13 限制表与陷阱清单；`SKILL.md` **红线新增「大整数」一条**（U38 正是 agent 易犯的写法）、
  陷阱速查 4 行、场景清单；`scenarios.md` **新增场景 7「雪花 id（大整数）的生成与回写」**；
  `README.md` 场景清单与手册特性描述。`db-guide.md` §11 红线第 6 条 + 报错速查 5 行。
- `sample/global.d.ts` 补 `toBigInt` / `toDouble` 声明（含 fail-loud 语义注释）。

**已知债 / 另案登记**

- **PG 语句缓存与混合参数类型（既有隐患，非本次引入）**：同一条 SQL 文本若在不同调用里绑定
  不同 Rust 类型的参数（字符串 ↔ 数字/大整数），sqlx prepared statement 缓存会给出协议级错误
  （`invalid byte sequence for encoding "UTF8": 0x00` / `insufficient data left in message` /
  `incorrect binary data format in bind parameter`），且与执行顺序相关。**v0.1.21 用纯数字+字符串
  即可复现**，与本次改动无关；已记入 `docs/numeric-limits.md` §4.5 与 devkit 陷阱表待专项处理。
- `u64` / `BIGINT UNSIGNED` 全链路未支持（读侧不再回绕为负数，但精确性不保证）。
- **数值型租户 id 列不受支持（既有）**：守卫注入的是字符串条件、insert 要求 `tenant_id` 为
  等于租户头的字符串，故 `tenant_id` 列为 BIGINT/INTEGER 时 PG 报
  `operator does not exist: bigint = text`（详见 `docs/numeric-limits.md` §4.8）。绕行：租户 id 用 TEXT。
- 内建序列分配原语（`max+1` 的并发竞态终态）未做。
- MySQL 侧真库验证未执行（本机拉不到镜像，用例已 env-gated 写好，`OJ_TEST_MYSQL` 可用时即跑）；
  PostgreSQL 侧已用真实 PG 18 跑通（含 `i64::MIN` 往返、`where` 标记比较、字符串负例、事务路径）。

## v0.1.21（2026-09-19）

**特性**

- **`oj migrate` / `oj fixture` / `oj schema diff` 新增 `--db <profile>`（多库运维闭环）**：
  三处瘦身装配（`migrate_cmd.rs::slim`）原先硬编码 config `db:` 段的 `default` 键，
  多库项目里非 default 的命名库**无法**走工具链——只能手工执行 SQL，账本
  `_oj_migrations` 与 `schema.yaml` 收敛都缺位。
  - `--db <name>` 即 config `db:` 段的键（`db: {default: …, analytics: …}` →
    `--db analytics`）；缺省仍为 `default`，**选库语义与 v0.1.20 一致**（`default` 缺失时
    的提示文案与收尾行措辞有更新，见下）。
  - **未声明的库名 fail-fast**，报错列出可用键（`--db "x" not declared in config
    (db keys: [...])`），绝不静默回落 default——与 `oj test --db`（v0.1.20）和
    `App::from_config` 的 `db_override` 同一条纪律：静默回落等于把迁移打在开发库上。
  - 语义不变：`--db` 只是换目标连接；账本、reconcile、`--baseline`、`--module`
    均**各库独立**。迁移工具**不读**模块级 `manifest.yaml` 的 `db:` 绑定（那是运行期
    路由，`src/bridge/guard.rs::bound_db`），故 `--db` 是**整轮**迁移的目标库而非逐模块
    解析——单一 profile 的项目逐库各跑一遍即可；模块绑定不同库的项目见下条「已知债」。
  - `oj migrate` 收尾行打印目标库（`… → db "analytics"`），避免多库下跑错库无察觉；
    `--db` 缺省时提示文案改为「迁移/fixtures/对账需要一个目标库」并列出已声明键
    （原文案写死 "（迁移/fixtures 作用于 default 库）"）。
  - **已知债（本次只登记不修）**：`--db` 是**整轮**目标库，`slim` 不解析模块级
    `manifest.yaml` 的 `db:` 绑定——多库项目须 `--db <profile> --module <M>` 逐组合跑，
    否则会把全部模块的迁移灌进同一库（静默重复，D002 不报）。登记于
    `docs/migration.md` §8 与 `docs/modules/04-oj-cli.md` §8。
  - 文档：`migration.md` 新增 §3.8「多库：`--db` 指定目标 profile」、改写 §6 限制 7
    （原「只作用 default 库」），`db-guide.md`（§1.1 库级迁移）、`cli2.md` /
    `user-manual.md` 旗标与用法、`ops-manual.md` 发布流程与排障表（新增
    `--db "x" not declared` 一行）同步。**devkit（发行交付物）**：`api-manual.md`
    命令表 / 交付跑法 / 打包部署步骤 / §10 db 段 / 排障表 / 已知限制全表，
    `SKILL.md` 发布检查与陷阱速查（`--db` 三条），`scenarios.md` **新增场景 6
    「多库项目按库迁移与对账」**（含整轮语义的踩坑），`README.md` 场景清单同步；
    顺带订正 devkit 两处陈腐描述：`oj test` 旗标表补 `--db` / `--anonymous`（v0.1.20 漏同步）、
    已知限制表「静态站点无 SPA 回退」改为「SPA 回落需显式开 `server.app_spa_fallback`」。

## v0.1.20（2026-09-19）

本版来自下游（plane）上游需求清单（U1–U37）的逐条回源码复核，交付四项：**匿名访问双层**
（路径通配统一 + `db.asTenant`）、**静态托管两条**（SPA 回落 + 每路由 meta 注入）、
**`oj test` 测试库隔离**、**构造器 LIMIT 可配与截断可观测**。设计文档（含 20 条专家评审处置）
见 `docs/superpowers/specs/2026-09-18-v0.1.20-upstream-support-design.md`。

**特性**

- **匿名访问：路径通配四形态统一 + `db.asTenant`（下游 U2，P0 阻塞点）**。下游痛点是双层阻塞：
  豁免路径匹配能力不足（深层 OIDC 路径进不来），且即便豁免进得来，handler 查租户表仍被
  `sql_guard` 拦（`tenant_id=None`）。
  - **通配四形态**（`server::path_matches` 与 `plugins/oj-auth` 的 `is_anonymous` **同语义**，
    两处实现互指注释 + 各自矩阵测试）：字面全等 / 尾 `/*` **严格一层** / 中段 `*` **恰好一段** /
    `**` **跨任意层**（含零层，`/idp/**` 命中 `/idp`）。段切分后回溯匹配，`%2e%2e`/`..` 段
    照旧在解析前被拒。
  - **`RequestInfo.anonymous`（新字段）**：**仅** server 的「命中 `tenant.anonymous_paths`
    且确实没带租户头」分支置 true。`tenant_id.is_none()` 有五个来源（租户未启用 / 豁免命中 /
    WS 帧 / 任务桥 / `oj test`），不能当匿名判据——用它会把 WS 与任务路径一并放行。
  - **`db.asTenant(id)`（新 op + JS 面，`db` / `DB(name)` / `tx` 内实例同面）**：匿名请求
    **声明**租户身份。与 `db.asSystem()` 相反——**防护机制不变**（构造器仍强制注入 `tenant_id`、
    裸 SQL 仍要求 mentions+param_has），只是身份由 handler 给出。三道 **fail-closed** 门禁：
    ① `tenant.allow_as_tenant: true`（新键，**默认 false**）；② 请求为匿名；③ `id` 非空。
    不满足即**抛错**（`nofast` op，拒绝原因必须回到 JS）。**请求级且只能设一次**（已带租户头 /
    二次调用 → 抛错，防运行期切换身份），调用打审计日志。
  - 定位是**授信 handler**：平台无从校验 id 是否为真实租户，红线是 id 必须服务端派生
    （token → 查表 → 租户），绝不可直接取 URL 参数（见 `scenarios.md` 场景 1 / §8 风险）。
- **静态托管：SPA 深链回落 + 每路由 HTML meta（下游 U1）**。原静态兜底「未命中即 404」，
  SPA 深链接刷新不可用；也没有任何 per-route 模板能力。
  - `server.app_spa_fallback`（**默认 false**）：未命中 + 无扩展名 + `Accept` 含 `text/html`
    或缺失或 `*/*`（curl 默认）+ **不在 `api_prefix` 下** → 回落 `index.html`。排除 API 前缀是
    硬约束：`app_prefix="/"` 时否则会把拼错的 API 路径吞成 200，掩盖真实 404。
  - `server.html_meta`（目录名，**默认关闭**）：送出 HTML 时按请求路径读
    `<app_path>/<html_meta>/<path>.json`（`/` 与目录 → `index.json`），把白名单键注入
    `</head>` 前：`title` / `description` / `canonical` / `og:*`（`property`）/ `twitter:*`
    （`name`）。**只注入标签、绝不注入脚本**（静态响应拿不到 CSP nonce），值一律 HTML 转义；
    未命中 / 无 `</head>` / JSON 非法 → 原样返回（零副作用）。meta 目录自身**不对外公开**
    （`resolve_static` 对该目录返回 None）。不做 SSR——产物由构建期离线生成。
- **`oj test` 测试库隔离（下游 U33）**：原 `oj test` 复用的 `db.default` 就是开发库，下游实测
  读到 1000 行非种子数据、甚至写坏开发库。
  - `App::from_config` 收 `db_override` 并在**装配期**算出 `db_key`，`migrate.apply_all/verify_all`、
    `build_schema_and_modules`（schema 内省）、`seed.replay_all`、`load_fixtures` **四处全部跟随**
    ——只改运行期 `bound_db` 会让 test 库无表无种子，比现状更糟。
  - `oj test` 默认策略：config 声明了 `db.test` ⇒ 用它；否则醒目 WARN 后继续 `default`（不静默）。
    新增 `--db <name>`（未在 `db:` 段声明即 fail-fast）与 `--anonymous`（以匿名请求身份跑，
    便于测 `anonymous_paths` 覆盖的公开面）。启动打印 `oj test: using db "..."`。
  - 运行期 `bound_db` 解析顺序：**显式 `DB("name")` → manifest `db:` 绑定 → `db_override` →
    `"default"`**（`StableState.db_override` 经 `Extras` 注入）。
- **构造器 LIMIT 可配 + 截断可观测（下游 U30）**：顶层 select 原隐式 `LIMIT 100`、显式 limit
  被 clamp 到 1000，**截断完全无信号**（下游「>100 条静默少数据」）。
  - 新配置段 `db_query: { default_limit, max_limit }`（默认 100 / 1000，硬顶 100000）。
    装配期校验 `1 ≤ default_limit ≤ max_limit ≤ 100000`，`0` 与倒置区间 fail-fast；
    结构体 `deny_unknown_fields`——键名拼错（如 `default`）**启动即报错**，不静默取默认值。
    **注意不能写进 `db:` 段**（`db` 是 name→DSN 的 map，键即库名）。
  - 归一化在 **op 层**（`normalize_limit`，不穿透 `build_statement` 递归签名）：顶层
    `limit=None` → `default_limit`；显式 → `min(limit, max_limit)`。保留「嵌套/子查询
    不隐式截断」语义。`toSQL()` 走同款归一化（诊断与执行口径一致）。
  - 截断信号：`applied = min(显式或默认, max_limit)`，结果行数 ≥ `applied` ⇒ 响应带
    `X-OJ-Row-Limit: <applied>` 头（含「显式 limit 被 clamp」这类旧版静默情形）。
    **信封形状不变**（`{code,msg,data}` 契约不动，下游 12 个生成 client 零改动）。
- `--db` / `--anonymous` 同时补入 `oj test --help` 与 `docs/testing.md` 旗标表。

**修复**

- **oj-auth 与 server 的匿名通配语义分叉**：`plugins/oj-auth` 的 `is_anonymous` 原为
  `starts_with` 前缀匹配（尾 `*` = 任意深度），与其自身注释及 `docs/builtin-api-auth.md` 的
  「一层通配」矛盾，也让「同一份 `anonymous_paths` 在租户与鉴权两道守卫下表现不同」。
  统一为四形态（与会话无关的纯段匹配），两处实现注释互指，各补通配矩阵测试。
- **`sample/package.json` 的 `test:api` 路径写错**（既有缺陷，本次接线 `npm test` 时暴露）：
  npm 以**包目录**为 CWD 执行脚本，脚本里的 `./bin/oj` 与 `-c config.yaml -d src` 却按
  「CWD = 仓库根」写 → `npm run test:api` 在最后一步必失败
  （`sh: ./bin/oj: No such file or directory`）。改为 `cd .. && … ./bin/oj test -c
  sample/config.yaml -d sample/src`（与 CI 命令同形）。此前未暴露是因为 CI 直接在仓库根
  调 `./bin/oj`，本地统一入口少被走。
- **`oj test` 运行时装配缺口**：`StableState` 新增字段在 `with_dbs_and_loader` / 测试夹具 /
  `oj/src/app.rs`（`oj test` 直建 runtime）三处同步，避免 server 与 `oj test` 行为分叉；
  `oj test` 的 `op_client_dispatch` 显式构造 `RequestInfo { anonymous, ..Default::default() }`。
- **类型面（`.d.ts`）与运行时/样例对不齐**：用 `tsc -p sample/tsconfig.json` 实测，样例在
  「本手册宣称 `global.d.ts` 是类型权威」的前提下有 **30 处报错**（此前无类型门禁，属静默腐烂）。
  - `QueryBuilder.all()` 声明为 `Promise<Json[]>`，而运行时返回的是**行**（列名 → 值）——
    于是 `rows[0].password_hash`、`{...row}` 全部报错（20 处，散在 auth/idp/oidc/cert/order）。
    改为 `Promise<Row[]>`（与 `db.query` 同形）；`db.tx` 的回调参数改为 `TxInstance`
    （`Omit<DBInstance, "tx">`——嵌套事务被运行时拒绝，原声明却让 `tx.tx(...)` 通过类型检查）。
  - **`sess` 未声明**（`Cannot find name 'sess'`，2 处）：WS 帧池的会话上下文
    （`sess.id` / `sess.state`，由 `ws_connect` driver 注入）此前只在 API 手册里，类型面缺失。
    新增 `WsSess` 接口 + `declare global { const sess }`，并写明 `state` **必须可 JSON 序列化**
    （不可序列化时该帧状态回传被丢弃，连接不中断——对应 `frame_pool.rs` 的 `Option<Value>` 语义）。
  - `client.ws().next()` 的三态（帧 / `{closed: true}` / `null` 超时）原声明为
    `TestWsFrame | { closed: true } | null`，调用方取 `binary`/`data` 必然报 2339（10 处）。
    改为带可选判别位的 `TestWsFrame | TestWsClosed | null`（`closed?: false`），
    样例测试加 `expectFrame()` 收窄（顺带把「拿到非帧」从 TypeError 变成显式断言失败）。
  - 样例随类型收紧补 3 处 `String(...)`（`Row` 的列值是 `Json`，直接传 `string` 参数不合法）。
  - `sample/tsconfig.json` 的 `include` 补 `unit/**/*.ts`（L2 spec / mock 此前不在任何 tsconfig
    内，编辑器取不到 `json`/`db` 等全局类型），`exclude` 补 `unit/vitest.config.ts`
    （其 `node:fs`/`vite` 依赖需要 `@types/node`，本工程未安装）。
  - L2 mock（`sample/unit/mocks/oj-globals.ts`）补 `asSystem` / `asTenant`（与 bootstrap 同形，
    返回同一实例），否则写了 `db.asTenant(id).table(...)` 的 handler 在 L2 里 TypeError。
  - `docs/devkit/api-manual.md`：`.all()` 的返回标注由 `Promise<Json[]>` 改为 `Promise<Row[]>`
    （总表本已列出 `sess.id / sess.state`，类型面此前缺失）。
  - 验证：`tsc -p sample/tsconfig.json` **0 error**；`vitest run` 12/12 通过；
    `./bin/oj test -c sample/config.yaml -d sample/src` 43/43 通过。
  - **类型门禁进 CI**：`sample/unit` 加 `typescript` devDependency（钉 `5.6.3`，随
    `npm ci` 安装）与 `npm run typecheck`（= `tsc -p ../tsconfig.json`）；
    `sample/package.json` 加同名脚本（委托 unit）并纳入聚合入口
    （`npm test` = `typecheck` + `test:unit` + `test:api`）。CI 两处挂载：
    `plugin-matrix.yml` 的 `sample-tests`（安装/类型检查顶到昂贵的 Rust 构建之前，
    fail fast）与 `release.yml` 的 `lint`（tag 推送发版前必过，job 更名
    `fmt + clippy + typecheck`）。负向实测：注入一处类型错误 → 退出码 2、报错定位到文件；
    移除后退出码 0。

**行为变更（三项，升级前请核对）**

1. **`oj test` 默认库 `default` → `test`**：config 声明了 `db.test` 的项目，测试数据将从
   `default` 改落 `test`（建表/seed/fixtures 一并跟随）。理由：写坏开发库是真实事故。
   不需要此行为时显式 `--db default` 即可。
2. **匿名路径尾 `*` 由「任意深度」收紧为「严格一层」**：受影响的是依赖旧 oj-auth 深前缀行为
   的 `auth.anonymous_paths` / `tenant.anonymous_paths` 条目（如 `/idp/*` 曾命中
   `/idp/.well-known/openid-configuration`）。启动期对含尾 `/*` 的列表打**聚合 WARN** 提示
   改 `**`（不静默收回授权面）。仅需一层的老配置无需改动。
   > **v0.1.23 订正**：这次收紧**只发生在 oj-auth 侧**（`auth.anonymous_paths`）。
   > `tenant.anonymous_paths` 自引入起即为严格一层——v0.1.19 的 `server::path_matches` 已是
   > `!rest[1..].contains('/')`，租户豁免（`server/src/lib.rs:364`）走的就是它。本条的
   > 「两条列表并列」措辞不精确；v0.1.23 起迁移 WARN 也只对 `auth.anonymous_paths` 生效。
3. **SPA 回落默认关闭**：`server.app_spa_fallback` 默认 `false`，需显式开启（不复用旧行为，
   避免 `app_prefix="/"` 的存量部署突然开始吞 404）。

**兼容性**

- `ABI_VERSION` 保持 **8**（无 repr(C) vtable 形状变更；`db.asTenant` 走既有 db 轴 op）。
- 新增/改动配置键一律 `#[serde(default)]`：`tenant.allow_as_tenant`、`server.app_spa_fallback`、
  `server.html_meta`、`db_query.{default_limit,max_limit}` —— 老配置零改动（除上述三项行为变更）。
- 首方插件版本保持随发布统一（`0.1.0`，semver 门禁为可选 pin，无清单 pin 该值）；
  `oj-auth` 行为变更已写入 `CHANGELOG` + `docs/builtin-api-auth.md`。
- `cargo build --release` / `cargo fmt --check` / `cargo clippy --release --all-targets -- -D warnings`
  / `cargo test --release --workspace` 全绿。

**文档**

- `docs/devkit/scenarios.md`（**新增**，随发行包 `devkit/` 分发）：场景速查——公开分享页匿名读
  租户数据 / SPA 深链回落与每页 meta / 测试库隔离 / LIMIT 分页陷阱 / 匿名路径通配，
  每篇「配置 + 代码 + 验证 + 常见坑」。
- `docs/devkit/api-manual.md`：API 表补 `db.asTenant` 与三道门禁；LIMIT 段改 `db_query` 可配 +
  `X-OJ-Row-Limit`；tenant 配置示例补 `allow_as_tenant` 与通配四形态；首页加场景集指针。
  `docs/devkit/{README,SKILL}.md` 同步索引与陷阱速查；`tools/xtask` 的 devkit 发行契约测试
  增 `scenarios.md` 断言。
- 过期描述订正：`docs/modules/02-config.md`（新键）、`docs/modules/03-server-http.md`（静态
  9/10/11 步 + 通配表格）、`docs/db-guide.md`、`docs/dev-guide.md`、`docs/user-manual.md`、
  `docs/tenant-guide.md`（asTenant 场景 + 通配 + 豁免说明）、`docs/testing.md`（`--db` /
  `--anonymous` / 默认 test 库）、`docs/modules/00-overview.md`、`docs/builtin-api-auth.md`、
  `docs/oidc-integration.md`、`docs/oidc-implementation.md`、`sample/config.yaml`（新键注释）、
  `sample/global.d.ts`（`DBInstance.asTenant`）。

## v0.1.19（2026-09-15）

**特性**
- **mail 轴：邮件投递（新插件 `oj-mail` + JS 全局 `Mail`/`mail`）**。顶层 `smtp:` 段存在即启用；
  段**一段两用**：整段（含凭据）经 `plugin_cfg` 适配器臂交给 `oj-mail` 插件建 transport，
  宿主另只吸收每个 profile 的 `allowed_from`/`allowed_recipients` 做前置校验——凭据不进宿主
  JS 面。**走适配器臂而非 `plugins:` 透传**：`plugins:` 非空即切严格清单模式，用它会顺带把
  运维的插件装配模式切掉（须列全所有插件）。
  - **多 profile**：`smtp:` 顶层除 `workers`/`queue_capacity` 外每个键都是一个 profile
    （键 = `Mail(key)` / `mail.send` 的 key）；未声明的 key 显式报错（不回落 default）。
  - **四种调用**：`mail.send`（异步 transport）、`mail.sendSync`（同步 transport，worker 内
    `spawn_blocking`）、`mail.enqueue`（入队即回**统一信封** `{code:0,data:{jobId}}`——**非**裸
    `jobId`；真实完成经 `mail.result` 与 bus 上送）、
    `mail.sendRaw`（RFC5322 原文投递，与 `attachments` 互斥）。宿主按方法**覆写** req 里的
    `sync`/`enqueue_only`（JS 侧串用无效）。
  - **队列 + worker 池**：有界队列（`queue_capacity`，满即**背压** `code:4`，不无界堆积）+
    `workers` 个 worker 串行投递；停机 graceful drain。**双通道反馈**：同步路（future resolve
    = 投递结果）与异步上送（`HostContext.deliver("mail.result")` → 宿主按白名单扁平化后存下
    （限长 + TTL）+ 经 bus 扇出给订阅者；`to`/`subject` 等一律不进反馈帧）。
  - **引用式附件**（字节不进 JS、不走 base64）：`{filename, blobKey|blob}`（blob 后端）或
    `{filename, path}`（项目根内本地文件，`ensure_within` 钳制 + canonical 句柄读盘防 TOCTOU），
    二选一；MIME 决议 = 显式 → 扩展名 → 魔数嗅探 → `application/octet-stream`。
  - **rustls 三模式**：`tls`（隐式 TLS）/ `starttls`（强制升级，不回落明文）/ `none`（明文，
    须显式 `allow_none_tls: true`，fail-closed）。认证 `login`（user+pass）或 `xoauth2`
    （静态 `access_token`；只给 `refresh_token` fail-loud）。lettre 0.11 + rustls 0.23.40
    单一版本、无 ring（provider 与框架同为 aws-lc-rs）。
  - **白名单 fail-closed**：`allowed_from`/`allowed_recipients` **全等**匹配（大小写不敏感；
    条目 = 完整地址或 `@domain`，不做子域通配），**空表 = 拒绝**——白名单是「越权发送」的
    唯一控制点，缺省放行等于开放中继。宿主侧 CRLF 一律**剥离**（subject/headers）或**拒绝**
    （地址）；`headers` 不得覆盖 From/To/Cc/Bcc/Subject/Sender/Return-Path/Reply-To
    （防白名单绕过与弱 spoof）。校验失败一律 `{code:5}` 信封（不抛异常）；
    仅「未配置 mail」抛错。附件另有单件/单封上限（`smtp.max_attachment_bytes` /
    `max_total_attachment_bytes`，超限 `code:5`）。
  - **FileTransport**：`file_transport: <dir>` 给定时不发网络，`.eml` 落盘（测试/归档通道）。
    `oj-mail` 的引擎与 transport 都在插件内，宿主零新增依赖（只 `lettre::Address` 做地址校验）；
    `ABI_VERSION` 保持 8。
  - **CI/工具**：`tools/xtask` 的 `PLUGINS` 增 `"mail"`（CI 矩阵与归置的单一真相源，不硬编码
    副本）；`cargo xtask plugin mail --check` 可预检。JS 类型面见 `docs/devkit/api-manual.md`
    第 6 章 mail 小节。

**修复**
- **mail：enqueue 契约 / worker 强引用释放顺序 / 停机 drain 可达 / 忙等**
  - **`enqueue` 回统一信封**：插件引擎原回**裸** `{jobId}`，与三层公开契约
    （`global.d.ts`、`api-manual` §6、`mail-smtp.md` §6「`res.data.jobId`」）不符 ——
    用户按手册写 `res.data.jobId` 会 TypeError 且拿不到 jobId 去 `mail.result()` 回查。
    引擎改回 `{code:0,msg:"ok",data:{jobId}}`；宿主加**纵深防御**（插件返回顶层无 `code`
    时包成信封，容忍旧/第三方裸载荷）；新增**真插件** e2e（`oj/tests/mail_e2e.rs` 的
    enqueue 用例：统一信封 + 以同队列 `send` 作屏障后 `mail.result(jobId)` 必命中）。
  - **停机 graceful drain 生产可达**（Important）：`MailEngine::shutdown` 此前只被测试调用
    （`allow(dead_code)`，引擎是插件内 `OnceLock` 单例、进程退出不 Drop）⇒ 生产停机实际**丢在途
    邮件**，与文档宣称矛盾。改为**零 ABI 变更**的控制报文 `{"__ctl":"drain","timeout_ms":N}`
    （走既有 `MailVtable::submit`），宿主在停机路径（`serve_cmd` 的 SIGTERM/正常退出，
    HTTP 停收 + 任务收场之后）经 `App::drain_mail` 调用；总超时 10s，超时告警不阻断退出。
    新增 `oj/tests/mail_drain_e2e.rs`（真装配 + 真插件：排空后新投递被拒，证明报文到达插件）。
  - **worker 强引用释放顺序**（Important）：`async move` 块的捕获变量只在 **future 被 drop**
    时释放（实测），故 worker 帧里的 transport 强引用晚于退出信号释放 —— 注释声称的顺序保证
    不成立。改为在发退出信号**之前**按依赖序显式 `drop(targets)/drop(deliver)/drop(rx)`，
    使 transport 的最后一份强引用销毁点确定落在 `rt.enter()` 内（不再依赖 tokio 回收任务的
    实现细节）；补「在途 job + 真 pool transport + Drop/drain 超时两条路径」回归护栏。
  - **`submit` 忙等烧核**（Important）：宿主 `FfiMailBackend::submit` 原用 `await_ffi`
    （`yield_now` 空转）驱动插件 future，而 SMTP 往返可达 `timeout`（默认 30s）⇒ 每秒把该
    isolate 的 `current_thread` runtime 空转烧满一核。改用 `await_ffi_poll`
    （`FFI_POLL_BACKOFF = 2ms` 退避；poll/take/free 与取消语义同 `await_ffi`），
    补用例钉住「pending 期间必须退避睡眠」（变异：换回 `await_ffi` ⇒ 20 次 pending 仅 409µs，红）。
  - **文档↔实现漂移与死代码**（Minor）：
    - `src/bridge/bootstrap.js`（注释，7-bit ASCII）与 `sample/global.d.ts` 曾把 `code:2`
      （SMTP 5xx）/`code:3`（鉴权）写成可用；实际**保留未启用**（均归 `1`）→ 两处改为
      「RESERVED / 保留未启用」，与 `docs/mail-smtp.md` §3 一致。
    - `src/bridge/mail.rs` 的 `resolve_attachments` 删除死变量 `hint`（含 `let _ = &hint;`）。
    - 插件 `message.rs` 的 `SendRequest.subject` 注释原说「raw 路原文 `Subject:` 会被剥离」，
      与实现（**保留**，结构化非空时覆盖）矛盾 → 订正为与 `build_raw` 一致。
    - 插件 `engine.rs` 的背压文案 `"queue full"` → 中文（「队列已满…下一步…」），
      `code:4` 语义不变；用例改为钉住新文案。
    - `src/bridge/ffi.rs` 的 `host_deliver` 原把「载荷非法」与「mail 未配置」都打成
      「mail 未配置」→ 细分 `DeliverRoute`（`Routed`/`NotConfigured`/`BadPayload`）分开告警。
- **mail：白名单匹配语义 / 附件上限 / 结果归属 / 裸 CR / 弱 spoof 头 / 文案**
  - **白名单匹配语义可被绕过**：原实现对条目做裸 `ends_with` 后缀匹配，三处
    越权面：① `allowed_from: ["noreply@x.com"]` 放行同域仿冒 `evil-noreply@x.com`；
    ② 漏写 `@` 的条目（`["x.com"]`）放行跨域 `a@evilx.com`；③ `[""]`（空条目）令
    `ends_with("")` 恒真 = **白名单等于关闭**。改为**全等**匹配（条目只能是完整地址
    （地址全等）或 `@domain`（域全等），大小写不敏感；**不做子域通配**，子域须显式
    `@sub.x.com`），并在**装配期**逐条校验条目格式（空串/裸域/首尾空白 → 启动失败，
    文案点名 `smtp.<profile>.<字段>[<下标>]` + 下一步）；匹配期非法条目 fail-closed。
  - **附件无大小上限 + 同步读盘**：新增 `smtp.max_attachment_bytes`
    （默认 10 MiB）与 `smtp.max_total_attachment_bytes`（默认 25 MiB），超限 `code:5`；
    `path` 路先取长度再读（超限文件不进内存）；读盘 `std::fs::read` → `tokio::fs::read`
    （内部 spawn_blocking，不再阻塞 isolate 的 `current_thread`）；插件侧再复核一次
    （纵深防御）。**背景**：附件字节由宿主读盘后经有界队列（容量 256）持有，无上限时
    project root 内任意大文件（含 `config.yaml` —— 里面有 `jwt_secret`/smtp 口令）可被一次
    调用读入内存并放大成内存 DoS。
  - **结果通道可枚举/可覆写**（Important，B3）：① `mail.result(key, jobId)` 原**忽略 key**
    且无归属校验；② jobId 由**插件**生成（`{pid}-{seq}`，可猜）；③ 宿主不剥调用方自带的
    jobId，同 id `put` 覆盖 → 任意模块可读他人结果并**覆写成 `code:0`**。改为：宿主生成
    jobId（每进程随机 16 hex 前缀 + 单调计数，**不可猜**；调用方传入值一律剥离；回执的
    `data.jobId` 钉成宿主值）；enqueue 路在 submit **之前**登记一张带归属（profile + 模块 +
    租户）的票，插件上送只能**填充一次**（未登记/重复一律拒绝，`DeliverRoute` 增
    `UnknownJob`/`Duplicate` 分别告警）；`mail.result` 只回本归属的结果（跨 profile/模块/
    租户 → `null`）。插件侧兜底 jobId 同步改为随机前缀形态。
  - **裸 CR 未中和（SMTP smuggling 半开）**（Important，B4）：`normalize_crlf` 原只补 LF 前
    的 CR、**保留裸 CR**，正文含 `X\r.\r\n` 时以裸 CR 为行界的接收端会提前结束 DATA、余下
    内容被当命令执行（可注入伪造 MAIL FROM/RCPT TO）。改为三种行尾（CR/LF/CRLF）**一律归一
    CRLF**（口径与既有「裸 LF → CRLF」一致；拒绝裸 CR 会让同类行尾有两种相反处置），并覆盖
    结构化 `text`/`html`；**头区**的裸 CR 仍**拒绝**（归一它等于凭空造出一个头）。
  - **弱 spoof 头面**（Important，B5）：结构化 `headers` 禁覆盖清单由
    From/To/Cc/Bcc/Subject 扩到含 `Sender`/`Return-Path`/`Reply-To`（宿主与插件同清单）；
    raw 路剥离清单增 `Sender`/`Return-Path`（`Reply-To` 保留：raw 是调用方自备原文、它不改变
    信封与发件人身份）；**raw 与结构化 `headers` 互斥**由「静默忽略」改为 fail-loud `code:5`。
  - **文案与告警**：白名单未命中的文案不再 `{:?}` 回显**整份白名单**（换个
    profile key 即可枚举他 profile 的内域/客户域），只回「未命中 + profile 名」+ 下一步；
    `messageId` 由 MTA 原始应答改为「队列号或截断到 64 字符」（去服务器指纹/队列信息）；
    `tls: none`（明文）的 profile 在启动时打 **warn 级**告警（含 profile 名与 host:port，
    点明「内网 CIDR 限制未实现」；`file_transport` profile 不告警）；文档明确
    **`code != 0` 一律不得自动重试**（`2`/`3` 未启用，永久失败与瞬时失败同归 `1`，
    从 `code` 分不出可重试性），未新增 `data.retryable`（见 `docs/mail-smtp.md` §3 的取舍说明）。
- **IDE 类型：`#` 别名报 TS2307、`QueryBuilder`/`json` 声明滞后**（`sample/global.d.ts`、
  `sample/tsconfig.json`、`sample/types/oj-modules.d.ts`）：
  - `QueryBuilder` 补 `join`（`{left,right}[]` + kind）/`distinct`/`groupBy`/`having`/`union`/`with`/`toJSON`；
    `DBInstance` 补 `leaf`/`and`/`or`/`not`/`fromJSON`/`asSystem`；`JsonApi` 补 `raw`（裸 JSON 200）；
    `WhereCond.field` 改可选并补 `not`（纯组合节点，与运行期 `condObj` 一致）。
  - **`#` 别名 TS2307**：`#x`/`#/m/x` 是「引用方模块」相对，TS `paths` 只能静态枚举模块目录，
    未创建或不在枚举内的别名（如 `#_shared/view`）报 TS2307。修法：新增**非模块** `.d.ts`
    （`sample/types/oj-modules.d.ts`）内的 `declare module "#*";` 作真 ambient 兜底——命中真实
    文件仍走真类型，未命中降级为 `any`（放在模块化的 `global.d.ts` 里无效，`paths` 命中时
    ambient 也被忽略，均为实测）。该文件随 devkit 分发（`copy_devkit` 增归置 + 守卫测试），
    业务项目须与 `global.d.ts` 一并拷入并纳入 tsconfig `include`（`docs/devkit/README.md`）。
- **路由：参数路由吞掉后到的静态兄弟（`server/src/routes.rs`，Important）**：`register` 的同
  pattern 去重原用 `matcher.at_mut(pattern)`——那是**路径匹配**而非 pattern 查找。已注册
  `/x/admins/{pk}` 时 `at_mut("/x/admins/me")` 会把 `me` 当成实参匹配成功 ⇒ ①**方法嫁接**：
  静态兄弟的 handler 被并进参数节点的方法表，`GET /x/admins/me` 落到 `{pk}` 的文件；
  ②**假冲突**：两个同动词静态（`me` / `session`）被判为 `route conflict`，请求期 500 且
  报的是无关文件；③`listing()` 列出实际不在树里的行。是否触发只取决于注册顺序（api 文件按
  路径排序：参数目录名 `pk` 排在 `session` / `sign-*` 之前即命中），所以此前只能靠给参数目录
  加 `zz-`/`{` 前缀改排序来规避。改为**按 pattern 字符串去重**：matcher 的 value 只存**槽位
  下标**（`usize`），真正的 `HashMap<method, Entry>` 移到表侧 `Vec`（`nodes`），pattern → 槽位
  由 `slots: HashMap<String, usize>` 记录，`matcher.insert` 每个 pattern 只调用一次。
  **静态段优先于参数段**由 matchit 自身优先级保证（与注册顺序无关）。release 直载
  `from_entries` 复用同一 `register`，一并修复。新增 4 条 unit 测试（含最凶的「同动词参数 vs
  静态」形态，并断言静态命中 `params` 为空），并做了**变异验证**：把去重换回 `at_mut` 后 4 条
  立即变红。实测：真实项目上旧二进制 2 条假冲突 + 4 个 500 + `oj test` FAIL，修复后 10 行路由
  全在表、7 个端点全 200、1/1 通过。文档同步 `docs/route-params-design.md` §5（去重不再走
  `matcher.at`、静态优先、冲突钉死）与 `docs/user-manual.md` §7.1（静态优先）。
- **路由冲突哨兵不再被后来的声明复活**（同上文件，Minor）：同一 `(pattern, method)` 被 **≥3 个
  文件**声明时，此前最后一个文件会把方法表里的 `Conflict` 冲回 `File` ⇒ 请求从 500 **静默变
  200** 且指向第三个文件（与 §5「同 pattern 同方法双声明 → 500」自相矛盾）。现在冲突**钉死**：
  保持 500，并再记一条 error 指出还有文件参与（测试 `table_conflict_survives_third_declaration`）。

**行为变更（升级注意）**
- **同位置异名参数现在是「结构性冲突」，release 会 fail-fast 起不来**（路由表改 pattern
  字符串去重的连带修正，升级务必核对）：`/x/{id}` 已注册时再注册 `/x/{name}`，此前因去重
  bug 被**静默合并**进同一节点（两条 URL 都可用，且参数名按先注册者算），现在按设计 §5 由
  matchit 报 `Conflict`：dev 是 error 日志 + **该 URL 404**（服务照常起），release 则因为
  `oj/src/app.rs` 把 `from_entries` 的 failures 当作致命错误 → **启动直接失败**（此前能起）。
  所以升级后「release 起不来 / 某条 URL 404」先查启动日志里的 `invalid route … conflict`。
  改法二选一：统一同位置的参数名（`/x/{id}` 一处即可），或把后来者挪出该位置（改成静态段或
  更深一层）。另：dev 与 release 的注册序不同（dev 按 api 文件全局排序、release 按
  `manifests.yaml` 锁顺序逐模块），跨模块的这类冲突在两个模式里丢弃的可能是不同文件
  ——见 `docs/route-params-design.md` §4/§5。
- **新增顶层 `smtp:` 段**：此前该键被忽略，现在会被解析——若旧配置里恰好有同名且**非映射**
  的键（如 `smtp: false`），启动会解析失败；改名或删掉即可。不写该段则行为完全不变
  （`mail.*` 调用报 `mail not configured`）。
- **配了 `smtp:` 但未装 `oj-mail` 插件**：不阻断启动，`mail.*` 调用报
  `mail not configured (config smtp: section missing, or oj-mail plugin not loaded)`
  ——与 es/auth 的「配置声明即 fail-fast」不同（mail 缺插件不构成安全失守，故意放行启动）。
  装插件：`cargo xtask plugin mail`。
- **`file_transport` 目录须先存在**（lettre 不建目录）；非空 `allowed_*` 是发信前提。
- **mail 双配置源互斥**：顶层 `smtp:` 与**非空** `plugins.mail` 同时出现时，
  此前 `plugins.mail`（原样透传）会**静默胜出**（改 `smtp:` 里的白名单/凭据不生效）；
  现在**装配期直接报错**（`pick one`），启动即暴露。`plugins: {mail: {}}`（空对象）
  不受影响 —— 它是「回落 `smtp:` 适配器」的写法（也是本仓 e2e 夹具的形态）。
- **白名单条目语义收紧**（需核对配置）：匹配由「裸后缀」改为**全等** ——
  ① `@x.com` **不再**覆盖子域（要子域须显式写 `@sub.x.com`）；② 裸域/空条目/首尾空白
  现在让**启动失败**（此前空条目会让白名单恒真）。若原配置靠后缀匹配「顺带」覆盖了一批域，
  请逐条补全。
- **`mail.result` 归属收窄 + jobId 形态变化**：enqueue 的 jobId 改由**宿主**生成
  （`<16 hex>-<序号>`，调用方传入值被忽略）；结果按「profile + 模块 + 租户」过滤 ——
  **跨模块回查不再可用**（改用 `bus.subscribe("mail.result")` 做通知）。
- **附件默认上限**：单件 10 MiB / 单封合计 25 MiB，超限 `code:5`；确有更大附件需求
  请在 `smtp:` 顶层调 `max_attachment_bytes` / `max_total_attachment_bytes`。
- **`sendRaw` 与 `headers` 互斥**：同时给会在宿主侧 `code:5`（此前静默忽略 `headers`）。
- **正文裸 CR 归一为 CRLF**：`text`/`html`/`raw` 正文里的裸 `\r` 由「原样保留」改为
  归一到 `\r\n`（防 SMTP smuggling）；raw **头区**含裸 CR 则直接 `code:5`。



**特性**
- 导入别名 `#x`（**本模块根**）/ `#/m/x`（**src 根**，首段 = 模块目录名）：共享库不再按目录
  深度数 `../`。`src/m1/a/b/c/d/e/f/g/api.ts` 引 `m1/_shared/xxx.ts` 写 `#_shared/xxx`
  （显式后缀 `#_shared/xxx.ts` 与目录索引 `#_shared` 同样支持），跨模块写
  `#/user/_shared/validate`。
  - **锚点由文件自身位置派生**：从引用方目录向上找最近的 `manifest.yaml` 祖先 = 模块根，
    其父目录 = src 根。于是 dev（`src/<m>/`）、release 产物（`dist/<m>-<v>/`，manifest
    原样复制）、tasks 镜像三处语义天然一致，**无需把 api 根路径穿透到装配点**（`LoaderShared`
    形状零变更；引用方在 `node_modules` 内不启用，不劫持第三方包的 `package.json#imports`）。
  - 模块外（`tests/` 用例目录、任务池）无锚点 → 明确报错并给下一步。
  - **release 语义**：`oj build` 期实化为版本目录相对路径（跨模块目标按
    `dist/manifests.yaml` 锁钉版本），产物内**不含** `#`。任务池非版本化 → 别名一律拒绝。
  - **S008**（`oj build` 内嵌，`--check` 同跑）：别名目标必须存在；`#/其他模块/…` 必须在
    `manifest.yaml` 声明 `deps`（跨模块代码耦合纳入与表归属 S003 同一套归属图）。既有
    **相对**跨模块引用不追溯——追溯会让既有项目升级后 build 直接失败。
  - **产物自洽断言**（两道）：每个产物文件内不得残留 `#`（`assert_no_aliases`）；构建末尾扫
    **本次产出的目录**（各模块版本目录 + tasks 镜像）内**任何**本地 specifier 都必须落到已落盘
    文件（`assert_dist_consistent`）——「dev 能跑、release 悬空」这类问题从运行期静默炸变成
    构建期显式失败。不扫整个 `dist`：陈旧的他模块产物不该让本次构建失败。
  - `#` 与 Node `package.json#imports` 共用命名空间：项目声明了 `#` 开头的 imports 键 →
    S008 fail-fast（避免 Node/vite 与 oj 两套解析器分叉）。
  - 编辑器/测试工具对齐：`sample/tsconfig.json` 补 `paths`（`"#/*": ["./src/*"]` +
    `"#*": [各模块 /*]`；值须带 `./` 前缀，否则无 `baseUrl` 时 vite/esbuild 会告警；
    不放 `baseUrl` 以免改变裸包解析）；L2 单测新增
    `sample/unit/vitest.config.ts`（`resolveId` 插件镜像同规则，否则被 spec 直接 import 的
    模块内文件用了别名即解析失败）。

**修复**
- **目录索引导入在 release 悬空**：`import x from "../_shared"`（= `_shared/index.ts`）dev 能跑，
  build 却因改写只做「末段补 `.js`」而产出 `../_shared.js`（不存在的文件）。构建期改为
  **探到真实文件**后产出 `_shared/index.js`。
- **构建期改写口径与运行期分叉**：主构建路径此前是行级 `from "…"` 口径，漏**副作用**
  `import "…"` 与**动态** `import("…")`（tasks 镜像用的是另一个更全的扫描器）。现将两侧
  归一到唯一扫描器 `bridge::import_scan::specifier_spans`（跳过注释/普通字符串与模板串，
  返回字节 span，支持一行多 specifier；build 与 checks 共用，同 `bridge::guard::extract_tables` 先例）。
- **`api.ts` 导入禁令可被前缀绕过**：守卫此前只扫相对 specifier，`#item/api`、
  `#/user/item/api` 可溜过。现扫全部本地 specifier（npm 包内子路径 `pkg/api` 不在守卫面）。
- 构建期与运行期**共用同一份解析探针**（`resolve_relative` / `resolve_alias`），
  「dev 能跑、release 悬空」的一类缺陷在结构上被消掉。
- **L2 db mock 缺构造器面**：v0.1.17 起 sample 多处改用 `db.table(...)` 构造器，而
  `sample/unit/mocks` 只实现了 `db.query`/`exec` → `npm run test:unit` 在 HEAD 即 2 例失败
  （`db.table is not a function`）。新增 `mocks/query-builder.ts` 镜像 `bootstrap.js` 的
  `builderFromReq` API 面（select/where/orderBy/limit/offset/insert/update/delete/returning/
  all/run/toSQL + `update|delete` 无 where 即抛的守卫），SQL 按规范形渲染（小写、`col, col`、
  `?` 占位；真实渲染由 sea-query 按方言产出，mock 不复刻方言），未覆盖形态直接抛错。
  L2 12/12 恢复绿。
- **Windows 别名解析误判「未找到模块根」**：`module_root_of` 用词法 `starts_with(project_root)`，
  而 `canonicalize` 给 referrer 目录加 `\\?\` verbatim 前缀、`ModuleSpecifier::to_file_path`
  还原时又剥掉——同一条长名路径仅差此前缀，导致 `oj build` 内省（`alias_build_materializes_to_versioned_relative_paths`）
  在 Windows CI 失败。现新增 `strip_verbatim` 在比较前归一两侧前缀；并在构建入口（`run`）与
  dev 服务端（`app.rs`）对 `src`/`project_root` 统一 `canonicalize` + `strip_verbatim`（与
  `resolve_to_segs` 的 `strip_prefix`、`oj-plugin-ffi` 的 `dunce::simplified` 同约定），
  Windows 与 unix 路径形态从此一致。新增 `#[cfg(windows)]` 回归用例
  `module_root_of_tolerates_verbatim_prefix_mismatch`。

**行为变更（升级注意）**
- **本地 import 目标必须是 `.ts`**：`import "./x.js"` / `import "./d.json"` 这类**非 `.ts` 目标**
  在产物里没有对应文件（`collect_module` 只转译 `.ts`），此前会静默产出悬空 specifier、
  release 才炸；现 `oj build` 直接失败并给出下一步。若你的项目依赖该写法，请把目标改成 `.ts`
  （或把内容内联）。
- **`manifest.yaml` 只允许出现在模块根**（`src/<module>/manifest.yaml`）：嵌套声明会让 `#` 别名的
  锚点（向上最近的 `manifest.yaml`）指向嵌套目录，静默改写整棵子树的别名语义 → 现 fail-fast。
- **tasks 池 import 不得越过池根**（跨模块相对导入等）：任务池是非版本化资产，只镜像
  `dist/<tasks.dir>/`，池外目标在产物里必然不存在 → 现 fail-fast（此前静默悬空）。
- **release 模式不再解析别名**：`resolve_alias` 在 `ts=false` 时直接报错（产物本不该含 `#`；
  此前同模块别名会"半可解析"、跨模块悬空，语义不一致）。

**评审修订（开发 / 架构双专家，处置记录见 spec §12）**
- 修：**拼接实参的动态 import 被误改**（`import("./locales/" + lang)`）——`import(`/`require(`
  形态要求实参为孤立字面量（闭合引号后只能跟 `)` / `,`），`from` 形态不允许 `(`（排除
  `Array.from("./x")` 这类方法调用）。这是本特性引入的回归，已由 core 单测钉住。
- 修：**检查比运行期更严**——`checks::collect_ts` 与 `build_cmd::walk` 此前不跳过 `node_modules`
  （运行期明确跳过），第三方源码可致 S008 误报、甚至被打进产物；两个 walker 现与
  `resolve_inner` 口径一致。
- 修：**扫描器下移到 core** `src/bridge/import_scan.rs`（build 与 S008 共用唯一实现），
  解掉「结构检查层依赖构建管线」的分层倒挂（同 `bridge::guard::extract_tables` 先例）。
- 修：构建期改写报错补上**违规文件路径**（此前只报目录、无下一步）。

**文档 / 杂项**
- sample 迁移为两种写法并存（别名：`user/account`、`admin/menu-list`、`cert/renew`、
  `auth/refresh`、`order/list`、`idp/token`、`oidc/callback`；相对：`admin/role-item`、
  `cert/item`、`idp/login`、`idp/authorize`、`oidc/login`、`oidc/logout`）；
  `idp`/`oidc` 的 `manifest.yaml` 补 `deps.auth`（S008 要求）。
- 手册：user-manual §4/§8、api-manual §5、dev-guide §7、cli2 build、testing §L2、
  sample/MODULES.md 补别名规则与边界（含「只能在模块内用」「跨模块需声明 deps」、
  tsconfig `#*` 手维护）；user-manual §12 与 api-manual §12「已知限制」表补新约束；
  内部走读 docs/modules 01/04/07/08 同步（build 改写函数改名与两道断言、S008 进规则表、
  L2 mock 的构造器面）；devkit SKILL.md 补新模块 checklist 与常见陷阱三行；README /
  README_cn 特性列表补别名一条；cli2 的 `--check` 规则范围与 route-params-design 的过时段
  标注同步。
- **tests：Windows 回归用例 `module_root_of_tolerates_verbatim_prefix_mismatch` 实参错配**
  - 该用例旨在验证 `module_root_of` 在 `from_dir` 与 project_root 的 `\\?\` 前缀**不一致**
    （canonicalize 加前缀、to_file_path 剥前缀）时仍命中模块根；但两向断言都把**referrer**
    目录（`with_prefix`/`no_prefix`）当成了 `root` 参数，方向一只把两者归一成同一个
    `src/m1/a/b` 路径、找不到 manifest 直接 `d == root` 跳出 ⇒ 返回 `None`（CI 在 Windows 红）。
  - 修正：方向一传 `from_dir = no_prefix` + `root = proj_root_prefix`（canonical 项目根），
    方向二传 `from_dir = with_prefix` + `root = proj_root_plain`；`module_root_of` 对二者均
    `strip_verbatim` 再比、返回无前缀模块根，故两向期望统一为 `strip_verbatim(canon/src/m1)`。
    函数逻辑未动（其前缀归一本就正确）。

## v0.1.17（2026-09-15）

**特性**
- 构造器 `insert` 取回自增主键：`db.table("t").insert({...}).returning(["id"]).run()` →
  行数组 `[{id: n}]`（不带 `returning` 时仍返回受影响行数）。列过白名单
  （`unknown column '<c>' in insert returning`），仅 insert 接受——动词×字段矩阵在 op 侧
  权威校验，`select/update/delete` 报 `<verb> does not accept returning`。
  pg / sqlite 由 sea-query 渲染单条 `RETURNING` 语句、**一次往返**；mysql 方言无
  RETURNING，只接受**单列**，在同一执行目标上两步取 `LAST_INSERT_ID()`（非原子，并发请放
  `db.tx` 内）。`toSQL()` 产物同步带 RETURNING。

**加固**
- 补「事务 × 多租户」回归（此前只有池路径用例）：租户注入发生在 `resolve_target`
  **之前**，与「走池还是走会话」正交——`tx.table(...)` 与 `db.table(...)` 的改写完全一致
  （事务内 select 收窄到当前租户、insert 强制写当前租户、update 改不到他租户的行、
  回滚不留痕）。

**文档 / 杂项**
- sample 三处 `insert ... returning id` 裸 SQL 改为构造器（admin/menu-item、
  admin/role-item、cert）——此前这些裸插入在 `sql_guard=warn` 下会静默写入无 `tenant_id`
  的行（裸 SQL 只查「文本里有没有 tenant_id」，不注入）。
- api-manual（DML：returning 小节；事务：租户防护说明）、db-guide（§4 事务改用构造器、
  §7 DML returning）、global.d.ts（QueryBuilder 补 insert/update/delete/run/returning/toSQL
  声明——此前只声明到 select/all）。

## v0.1.16（2026-09-14）

**特性**
- WS 二进制帧支持（Plane 协同文档/Yjs 场景解锁；PRD
  `plane/docs/ever/prd/oj-feature-request-ws-binary.md`）。入侧：客户端 Binary 帧（opcode 0x2）
  原字节透传，`http.body` 为 `null`（不再 `from_utf8_lossy` 产生垃圾），新增
  `http.bodyBytes(): Promise<Uint8Array>`（文本帧同样可用，返回原始帧字节）。出侧：
  `ws.send(data)` 接受 `string | Uint8Array`——string → Text 帧（0x1）、Uint8Array →
  Binary 帧（0x2），帧型由参数类型决定。`sess.state` 语义不变（必须可 JSON 序列化；
  Yjs awareness 等二进制状态走 base64 或 kv，见 api-manual §13）。
- bus 字节化（ABI 7 → 8，**需同步重编全部插件**）：`bus.publish(topic, data)` data 传
  `Uint8Array`/`ArrayBuffer` → 订阅 WS 会话收 Binary 帧（原字节，不包信封）；JSON 数据行为
  不变（`{"topic","data"}` Text 帧）。wire 约定：JSON → record payload = 信封 UTF-8；
  字节 → record payload = 原始字节；消费侧启发式（UTF-8 且为含 topic+data 的 JSON 对象 →
  文本信封，否则二进制透传）。FFI `EventBrokerVtable.publish` data 与 `HostContext.deliver`
  payload 改 `RBytes`（stabby Vec<u8>）；oj-bus-kafka / oj-bus-rabbitmq 消费循环去 lossy
  直通字节。
- 命名 MQ 二进制载荷（零 ABI，`OjMqMessage` 词汇表扩展）：`Kafka("x").send(topic,
  {value: new Uint8Array(...)})` / `RabbitMQ("x").publish(..., uint8array, ...)` → base64 进
  `value_b64`，record 载荷 = 原始字节；poll 侧非 UTF-8 载荷 → `value = null` +
  `value_b64`（base64 字符串）。
- `oj test` L1 WS 帧测试面 `client.ws(path)`：首次使用惰性起 127.0.0.1:0 本地服务
  （真实路由 + 真实帧循环），`send(string|Uint8Array)` / `next(ms?) → {binary,data} |
  {closed:true} | null` / `close()`。可运行用例 `sample/tests/ws-bin.test.ts`（模块
  `sample/src/echo-bin/`：二进制回显，字节相等 + 非 UTF-8 无损）。

**修复**
- `oj test` 的 `client.ws(path)` **服务端主动推帧读不到**：隧道只在 `send()` 内惰性建立，
  `next()` 拿 `null` 句柄调 `op_client_ws_next` → `TypeError: expected u64`。而 connection
  钩子里的 `ws.send`（连接即推送）与 bus 广播都发生在客户端开口之前 → 首帧必丢。改为
  `send`/`next`/`close` 共用一个惰性建连、`close()` 未建连即空操作；补回归用例
  `ws server-push`（读 `/news/ws` 的连接钩子帧）。
- `client.ws(path).next()` 的**文本帧解码恒抛** `ReferenceError: TextDecoder is not
  defined`：test ext 不注册 deno_web，运行时无 `TextDecoder`（同 G① 的 `atob` 缺口）。
  原实现依赖 `new TextDecoder()`，而样例只读过二进制帧故从未暴露；现自带最小 UTF-8 解码
  （1–4 字节含代理对），并把 `sample/src/echo-bin/ws.ts` 改为**帧型忠实回显**使其可覆盖
  （文本帧→文本帧、二进制帧→二进制帧），补用例断言 `"ping ✓ 汉字 😀"` 原样往返。
- blob-s3 插件：**明文 http 端点下整个 s3 驱动不可用**。object_store 默认 `allow_http=false`
  → reqwest 客户端 `https_only(true)`，于是 `endpoint: "http://…"`（= `sample/config.yaml`
  自带的 MinIO 示例）在「建请求」阶段即报 `builder error for url (…)`（0 retries / 微秒级），
  put/get/url 全废；https 端点不受影响。现按端点 scheme 显式 `with_allow_http(true)`，并补
  **离线**回归测试 `http_endpoint_reaches_network_not_url_builder`（打本机必然关闭的端口，
  只断言错误类别 = 网络阶段而非建请求阶段）——env-gated 的 `real_s3_roundtrip_via_vtable`
  从不进 CI，正是这个 100% 断链漏进发布物的原因。

**文档**
- 新设计文档 `docs/superpowers/specs/2026-09-14-ws-binary-frame-design.md`（WsSend 统一
  枚举、bus wire 约定与启发式边界、ABI 8 清单）。
- api-manual §4（ws.ts 二进制帧小节 + bodyBytes 示例）、§6（http/ws/bus 表、命名 MQ
  value_b64、client.ws 行）、§9（client.ws）、§13（bus wire 约定与启发式边界、二进制
  状态建议）；SKILL.md 陷阱 +2；websocket.md §1.1 二进制帧 + 修正 http.body 旧表述；
  global.d.ts（WSApi.send 联合类型、http.bodyBytes、OjMqMessage.value_b64、TestWs）。

**CI/插件**
- `cargo xtask plugin <name> --check` 门禁随 ABI 8 生效；旧 ABI 7 cdylib 报
  `plugin ABI mismatch: plugin=7 host=8`——`cargo xtask build` 重编即可。

## v0.1.15（2026-09-13）

**特性**
- `tenant.sql_guard` 多租户 SQL 防护（false（默认，不改写 SQL）| `"warn"` 注入+告警 |
  `true`/`"deny"` 注入+拦截）：`db.table()` 构造器自动注入租户条件——select 基表限定列
  注入、join 进 ON 子句（不影响 left join 语义）、条件树/子查询/union/with 递归、
  insert 强制当前租户值（mismatch 报错）、update/delete 自动收窄、sets 显式改
  tenant_id 拒绝（防行迁移越权）；裸 SQL（`db.query`/`db.exec`）查「完全遗漏 tenant_id」
  warn 告警 / deny 拦截（Deny 另要求参数数组含当前租户值；DML/DDL 未识别表 fail-closed），
  双引号/反引号标识符保留以兼容 toSQL 回放。逃生口 `db.asSystem()`：请求级 system 标志
  （ReqState 重置即失效）+ 服务端审计日志。schema.yaml 表级 `tenant: false` 共享表声明
  （缺省 true）+ config `tenant.shared_allow` 白名单交集生效（fail-closed），
  `validate_tenant` 挂三处：server 启动 / `oj build`（checks）/ `oj migrate`；
  `enable=false` 而 guard 非 Off 启动 warn。新人白话文档 `docs/tenant-guide.md`；
  api-manual 第 8/10 章同步。**已知边界**：租户头为客户端自报，防伪造须 JWT claims
  绑定（规划见设计文档 §7，另立任务）；裸 SQL 字面检查为 best-effort（只防完全遗漏）。
  设计/评审：`docs/superpowers/specs/2026-09-13-tenant-sql-guard-design.md`。

**CI**
- `ci(release)`：新增 `guard` 去重 job——`gh release create` 会把刚建的 tag 推回远端再次命中
  `push: tags` 触发整条流水线重跑（并自动把草稿转正），浪费三平台构建/测试资源。`guard` 在
  tag push 且对应 release 已存在时（即「自己推的 tag」）输出 `skip=true`，`lint`/`package` 加
  `needs: [guard]` + `if: needs.guard.outputs.skip != 'true'`，下游 `publish`/`publish-npm`/
  `smoke-npm` 级联跳过；真实 tag 推送与人工核对后重发仍走全量。
- `fix(ci)`：上条 guard 把 `publish-npm` 一并级联跳过（`needs: package` 在重爬 run 里被
  取消），且重爬 run 无 dist 产物可供 `npm-publish.sh` 使用——`publish-npm` 改为只依赖
  `guard`，产物按 run 类型二选一：首发 run 用本次构建产物；重爬/转正 run（skip=true）
  从 release 资产 `gh release download` 取同款产物，照旧走幂等 publish（已发布即 skip）。
  新增 `release: types: [published]` 触发：草稿（dispatch draft=true）不发 npm，人工核对
  点「发布」转正那一刻由 release 事件接续补发 npm（guard 对 release 事件输出 skip=true，
  重型 job 全跳）——草稿门禁由此真实生效；tag 重爬 run 退化为幂等空跑。
  `publish-npm` 加 job 级 `concurrency: npm-<tag>`（不取消、排队）：转正瞬间 release run
  与重爬 push run 并发双发 npm，publish_pkg 虽幂等（npm view + 409 re-view），但 409 后
  re-view 撞上 registry 传播延迟可能误判失败，按 tag 串行化硬消除该窗口。

**文档 / 杂项**
- db：文档与 sample 全面改写为 `db.table(...)` 构造器语法，替代原生 `db.query` 参数化查询——
  `docs/`（db-guide / user-manual / dev-guide / bridge / testing / cli2 / route-params-design
  / devkit SKILL & api-manual / superpowers plans & specs / MODULES）+ `sample/src/**/api.ts`
  （account / item / profile / order-{account,detail,list} / auth-{login,refresh} / idp/login /
  oidc/callback / cert/* / admin/*）。构造器不支持的列别名 / `RETURNING id` /
  `last_insert_rowid` / 动态列清单 / join 别名等场景保留原生查询（注释标明）。

**修复（集中审查）**
- guard：`Join.tenant_id` serde 预设可被 `db.fromJSON` 投毒（绕过 JS 链层直喂 serde，
  评审 P0）——`apply_tenant` 改为对受约束 join 表**无条件覆盖**注入值，JS 预设永不生效；
  tokens() 此前整段跳过 `"…"`/`` `…` `` 引用标识符 → `FROM "t"` 对表提取失明（裸 SQL
  守卫静默放行）——引用标识符内容现在成词，`"t"` 形态可见（toSQL 回放从 vacuous pass
  变为真校验）。附回归用例：fromJSON 投毒覆盖 + 引用标识符单元/行为用例。
- oidc_e2e：夹具 `_platform` 补 schema.yaml（users 表声明）——本版本内 idp/login 改写
  为 `db.table()` 构造器后，表须经 SchemaRegistry 白名单（registry 来自
  schema.yaml，seed.sql 只建物理表），夹具缺声明致 login 500、set-cookie 缺失 panic。

## v0.1.14（2026-09-12）

**特性**
- `db.table` 查询构造器（对齐 xorm builder / sea-query，单 op 扩展 + toSQL）：`select` 等价 +
  `toSQL` 只构造不执行（`op_db_query_sql`，含方言占位符 + 参数）；嵌套条件树
  `and/or/not` 递归编译（深度 8 / 叶子 64 上限）+ JS 条件对象（工厂 / 不可变组合 / tree /
  fields / has，零新 op）；`Verb` 动词 + 动词×字段兼容矩阵（op 侧权威校验）；DML
  `insert/update/delete`（tx 路由 + 返回行数 + `run()` 终执行）；`join` 联表（inner/left，
  限定列校验，自 join 拒绝，join 表过归属守卫）；聚合列（fn 枚举 + `distinct`）+ `groupBy`
  + `having`（聚合别名 op 侧展开，PG 方言兼容）；`toJSON/fromJSON` 序列化（快照复原可继续链 /
  执行）；`where` 子查询（`in` / 标量比较）+ `exists` + 嵌套 `select` 地基
  （`REQ_NEST_MAX=4`）；`union/union all`（显式列 + 列数校验 + 成员禁排序分页，嵌套禁
  unions）；`case` 列 + 窗口函数列（`row_number/rank/dense_rank`，别名不过 having 台账）；
  非递归 `CTE`（`with`，虚拟表列白名单，CTE 名跳过归属守卫）。
- `oj server --daemon` 后台运行（unix `setsid` 重 `exec` / windows `DETACHED_PROCESS`）。

**实现**
- `op_db_query_build` 拆 `guard_req` + `build_statement` 两段（`select` 等价）；`ColCtx`
  限定列解析（六处共用，`apply_op` 泛化）；`CondTree` 手写 `Deserialize`（按键唯一分发，
  空组 / 多键精确报错）。

**修复**
- `fix(query)`：守卫遍历 `CASE` 列内嵌套 `req`（F-1）+ 嵌套 `offset` 门禁 + `when` 数上限
  （统一审查修复）。

**文档 / 杂项**
- `docs(spec)`：`db.table` 设计（方案 A 单 op 扩展 + toSQL / 条件对象 / 序列化简 / 双评审
  架构+实现修订）；分阶段实施计划（7 Phase / 14 Task，TDD）。
- `docs(v0.1.14)`：`db.table` 构造器文档（DML / 条件树 / 条件对象 / join / 聚合 / toSQL /
  序列化）。
- `docs(db-guide)`：新人手册——配置 + JS 全量 `db` API + 边界红线；「写第一个 handler」补
  `async/await` 等价写法（sample admin 风格）；CTE 概念与原理解读（临时视图心智模型 /
  渲染形态 / 声明列契约 / 遮蔽与校验顺序）。
- `docs`：运维手册补 npm 分发段（`@oj-bin/*` 手动发布 + 内建门禁）。
- `build(deps)`：oj 测试依赖 `jsonwebtoken` 11.0.0（oj-auth 与根测试仍 9.3.1，树内双版本）。
- `test(e2e)`：query builder join + insert 走 HTTP 全链路。
- `build(docker)`：多阶段构建 + distroless runtime，glibc 2.31 基线。

## v0.1.13（2026-09-11）

**特性**
- **npm 分发**：`@oj-bin/oj` 主包 + 平台子包模板与 npmjs 展示页；`postinstall` 落盘
  `./bin`（支持面检测 + 原子替换 + `exit 0` 语义）；`npm-publish.sh` 装配 / 幂等发布 /
  门禁 / 置信断言 + dry-run 自检。

**实现**
- `fix(npm/postinstall)`：加固 bail 输出与 `INIT_CWD` 哨兵，避免击穿 `exit 0`。
- `fix(npm)`：避免 tarball 清单 `grep` 命中即退导致 `tar` 收 `SIGPIPE` 假失败。

**CI**
- `ci(release)`：新增 `publish-npm` + `smoke-npm`——npm 双发（失败标红不阻塞 Release）；
  `publish-npm` 草稿模式跳过（npm 不可撤回，人工核对后幂等补发）；发布门禁——源文件缺席
  冒烟（`deploy.sh` / `deploy.bat` / `release.yml`）。

**文档**
- `docs`：npm 分发方案 spec（平台子包 + optionalDependencies，双发不阻塞）→ spec 评审修订
  （改 scoped `@oj-bin/oj`、独立 `publish-npm` job、`postinstall` 加固）→ 实施计划
  （5 任务）→ 全分支终审报告归档（可合入，零 must-fix）；npm 安装段入 README（spec 同步
  `postinstall` 两处实现级修正）。

## v0.1.12（2026-09-11）

**修复**
- **release 产物在非构建机无法初始化 JsRuntime**（`Failed to initialize a JsRuntime:
  No such file or directory (os error 2)`，阻断级）。根因：deno_core 0.411 的
  `include_js_files!` 系列宏一律以 `mode=loaded` 产出
  `ExtensionFileSource::loaded_during_snapshot(spec, concat!(env!("CARGO_MANIFEST_DIR"), ...))`
  ——把**构建机绝对路径**烧进二进制；本仓未启用 startup snapshot，运行期按该路径读盘，
  非构建机上必然 ENOENT。受影响的不止自身 `src/bridge/bootstrap.js` 与
  `oj/src/test_ext/test_bootstrap.js`，还有 deno_web / deno_fetch / deno_net /
  deno_websocket / deno_webidl 五扩展共 40 个以绝对路径声明的 JS。
- 修复：新增 `build.rs`（版本取自 `Cargo.lock`，源码目录取自 registry 或 `vendor/`）
  把上述 deno_* 扩展 JS 构建期 `include_str!` 进二进制，运行期由
  `bridge::patch_fs_loaded_sources` 覆写为 `Computed` 源；自身两个 bootstrap 经
  `ascii_str_include!` 直嵌（去掉 `esm = [dir ...]` 声明）。所有 JsRuntime 入口
  （HTTP 池 / 任务 / `oj test`）统一经 `bridge_ext_init` / `oj_test_ext_init` 取扩展。
- 回归护栏：`ws_client_extensions()` 打补丁后不得再有 `!is_runtime_loadable()` 的源；
  该用例对构建机路径零依赖，任意机器可跑（不依赖源文件是否存在）。

**工具 / CI**
- 发布门禁 `cargo xtask smoke --bin <oj>`：把两个 bootstrap 与 deno_* 依赖源码目录
  临时改名后跑最小 `oj build`，任何残留的构建机路径依赖即失败（守护在返回/panic 时
  无条件还原，并先恢复上次中断残留）。`scripts/deploy.sh` / `scripts/deploy.bat`
  打包前串联，`release.yml` 三平台显式执行同一命令。

## v0.1.11（2026-09-10）

**特性（breaking）**
- server 准入门三态（无静默默认）：api（`--api-path`）与静态站点（`server.app_path` /
  `--app-path`）至少显式指定其一，皆未指定退出并提醒；皆指定则两者都必须存在，任一
  缺失退出；仅指定其一 → 只启用对应功能（api 缺席 = 纯静态模式，监听行标 `static-only`）。
  server 不再自动搜索 src/dist 兜底（test/migrate 保留搜索并对缺失目录就地报错）。
- CLI 路径语义：`--app-path` / `--api-path` 相对 **CWD** 解析（config 内
  `server.app_path` 仍相对 config 目录）。
- config `server.base` → `server.api_prefix`（serde alias 兼容旧键，两键并存报
  duplicate field 防漂移）；新增 `server.app_prefix`（默认 `/` = 全路径兜底）：非 `/`
  时仅前缀下 GET/HEAD 落静态（前缀剥除解析，前缀根 → index.html），前缀外 404，
  API 路由永远优先。

**实现**
- console 关闭时启动失败的最终退出原因仍直写终端：logging tee 保存原始 stderr fd
  副本（`echo_terminal`），main 错误出口补写（console 开启时不补，避免重复）。
- dev 缺省服务目录自 config 同级逐级向上搜索（每层 src 优先、dist 次之），不再相对
  CWD 选址；xtask 可执行产物拷贝改 tmp+rename——就地覆盖触发 macOS vnode 签名
  缓存毒化（execve 一律 SIGKILL）。

**修复**
- e2e 不再依赖仓库内 sample/dist（停止跟踪后 CI 新克隆静态根 fail-fast）。
- ws 闸门用例稳定性：WS_LIVE 归零/平静基线后再断言，消除 straggler 槽位抖动。
- vitepress 移动端根路径解析错位（ROOT 多上一级致 sync 失源）。

**文档**
- sample 运行入口统一为编译产物 `bin/oj`（docs / README / sample/README / CLAUDE.md
  弃用 `cargo run`，README 新增 bin/oj 专节）；devkit 手册与 skill 同步（准入门 /
  app_prefix / api_prefix / echo_terminal），vitepress 收录 sample 模块专题。

## v0.1.10（2026-09-09）

**特性（breaking）**
- WS 执行模型改「帧池」：每路由 W 个无状态 Worker（`ws.workers_per_route`，默认 2）从帧
  队列拉帧执行——内存与连接数解耦（会话态 ≈2KB/连接 vs 独占 6.2MB），帧超时毒化半径
  回归单连接。连接状态新增 `sess.state`（Rust 会话表持久，可 JSON 序列化）与 `sess.id`；
  「模块作用域 = 连接状态」写法废弃（现为 Worker 本地只读缓存）。
- 新增连接闸门 `ws.max_connections`（默认 1000，0=不限）：超限 upgrade 返 503。

**实现**
- bridge 新增 frame_pool（Scheduler per-conn 在飞=1 保序 / Worker 池 / 会话表 / 空池 linger
  退役）；`op_ws_sess_set` + `ReqState.ws_sess` 回传会话态；每连接 ws-js 线程撤销。

## v0.1.9（2026-09-09）

**特性（breaking）**
- `ws.ts` 契约改为生命周期钩子：`export default { connection, message, close, error }`——
  模块每连接加载一次、按事件触发，模块作用域即连接状态（原「整文件每帧重跑」写法废除）。
  订阅挪进 `connection()`（每连接一次）；`error(e)` 兜底帧异常、连接继续；`close()` 收尾
  恰好一次；帧超时必断连；至少导出一个钩子，全缺断连。返回值一律忽略，回帧显式
  `json.ok` / `ws.send`。

**实现**
- bridge 新增 `WsSession` 驻留会话（`ws_connect`/`fire`）：每连接独占 runtime、永不还池；
  JS dispatcher 装配钩子，零新增 op。server frame_loop 三任务（Reader/Writer/bus）不变。

## v0.1.8（2026-09-08）

**特性**
- `fetch` 换成官方 `deno_fetch` 实现，并注入 webpki-roots 根证书；https 请求与 wss 握手共用同一套信任链。

**修复**
- e2e：news 的匿名访问面收窄到 `/news/ws`，任务计数对齐。

**文档 / 杂项**
- fetch 语义切换说明 + `docs/websocket.md` 出站客户端章节（§7）。
- sample：清掉 WS 路由里冗余的匿名条目。

## v0.1.7（2026-09-08）

**特性**
- JS 侧可直接使用标准 WebSocket 客户端（注册 deno_websocket 及其依赖的五个扩展），附任务案例与 API 手册。

**修复**
- 显式安装 rustls CryptoProvider，修掉双 provider 并存导致 ws 客户端初始化 panic。

**文档 / 杂项**
- deno_core 0.410 → 0.411。

## v0.1.6（2026-09-08）

**特性**
- 命名 MQ 客户端：`kafka(name)` / `rabbit(name)` 按名字取用，走新增的 mq 轴 FFI 契约（ABI 仍为 7）；mq poll 用长轮询退避，不烧 CPU。
- 长任务池：JS 常驻任务由监督器托管，支持命名扫描、退避重启、优雅停机；`oj build` 会把 `tasks/` 一并镜像到 dist。

**修复**
- MQ 两轮统一审查整改：消费门禁语义、rabbit channel 泄漏、停机 e2e。
- 测试：SIGTERM 用例补 `#[cfg(unix)]`；插件 drive 改墙钟计时；tla probe 加锁避免并发污染。
- CI：release 上传按草稿 / 已发布分别处理，避开 immutable release 的 422。

**文档 / 杂项**
- 覆盖率三波推进（纯 Rust / 插件离线 / 环境实测），实测 87.82%。
- migrate/seed 启动日志改为「统计 + 错误」，不再逐条刷 INFO。
- 命名 MQ 与长任务手册、`docs/mq-tasks.md` 消费任务教学。

## v0.1.5（2026-09-07）

**特性**
- WS 文件命名统一小写（`ws.ts` / `ws.js`）。
- schema.yaml 支持联合主键（`pk: [a, b]`）。

**修复**
- CI：release 发布幂等，release 已存在则覆盖上传，不再报 create 失败。

**文档 / 杂项**
- sample 模块导览 `MODULES.md`。

## v0.1.4（2026-09-07）

**特性**
- 迁移账本改单表 + `module` 列，数据通道收敛，新增语句级执行日志。

**修复**
- Windows 静态 CRT 统一（`-MT` 注入、规避 MSYS 路径转换），消除 aws-lc-sys 混链告警。
- CI 补上「插件先构建再测试」顺序，以及 bootstrap.js 的 ASCII 红线守护。

## v0.1.3（2026-09-06）

**特性**
- OIDC 全套：内置 OP（discovery / jwks / authorize / token / userinfo）与 RP（login / callback / logout），含 PKCE、state+nonce、JIT 建号、按 tenant 路由到不同 IdP；浏览器跳转腿可用 `tenant.anonymous_paths` 免租户头。
- 鉴权解耦：jwt / bcrypt / crypto 沉淀为 bridge 原语；Bearer 守卫搬进 oj-auth 插件（新增 FFI auth 轴，ABI 5→6）；删掉内置 auth 路由，登录端点改由 sample 的 JS 实现。
- 插件注册改按轴 dlsym 探测（ABI 7），废弃 PluginRegistrations；插件自描述 + `GET {base}/plugins` 查询端点。
- `plugins:` 配置一段三用：键 = 严格清单，值 = 透传配置，空对象 = 回落；旧 list 写法废弃。
- `json.raw` 出裸 JSON。
- devkit（global.d.ts / API 手册 / skill）与主要文档重写对齐当前架构。

**修复**
- review-2026-09-06 整改：CI 守护缺口、clippy 门禁、测试分层。
- 插件 semver 统一取自身 Cargo.toml。
- Windows MSVC 统一静态 CRT（crt-static）。
- OIDC 终审项：jwks 空值守卫 502、code↔client 绑定、JIT 账号按 `oidc:<tenant>:<sub>` 隔离。

## v0.1.2（2026-09-05）

**特性**
- `json.ok` / `json.fail` 自动补 `content-type: application/json`。

## v0.1.1 及更早（2026-08-20 ~ 2026-09-04）

**特性**
- 运行时：deno_core 嵌入 + RuntimePool 复用、KillSwitch 看门狗（超时 408）、inspector、TS 转译与 ESM/CJS 模块加载、`ext_boot.js` 运行时补充。
- 路由与 CLI：目录镜像路由（任意深度 `api.ts`）、路径参数与 RouteTable、`oj server / build / test` 三子命令；build 按模块产出版本目录 + manifests.yaml + tgz，dev / release 模式自动判定。
- 业务能力面：多库 DSN、`db.tx` 单活跃事务、多租户中间件、JWT 鉴权、multipart 上传、blob（local / s3）、Redis KV、事件总线（redis / kafka / rabbitmq）、ES 薄封装。
- 插件系统：五轴注册表 → cdylib + FFI 契约落地，es / db-mysql / db-postgres / blob-s3 / bus-kafka / bus-rabbitmq / kv-redis 全部插件化，core 收敛为 sqlite-only。
- 证书：证书门禁（缺证书拒绝启动、过期限制 GET）、热重载与健康状态、`oj-cert` 工具（gen / renew）。
- 模块数据层：迁移引擎、`schema.yaml` 声明式、检查体系、schema diff、归属守卫。
- devkit：global.d.ts + TS API 手册 + agent skill 随包发布。
- 发行：跨平台打包、终端日志开关、deploy.sh。

**修复**
- 看门狗：terminate 改用 `v8::IsolateHandle` 修 SIGSEGV；KillSwitch drop 不再 join 自身（EDEADLK）并修掉线程泄漏。
- Windows 适配：路径分隔符 / 反斜杠路由键 / YAML 转义 / sqlite 相对 DSN 的 `\\?\` 前缀；kafka 原生依赖构建。
- 浮点绑定改 `Qv::Double` 防 f32 截断；reqwest client 构建失败 fail-fast。
- bus subscribe 失败回滚与按归属清理；插件 vtable 方法统一包 `catch_unwind`。
- `oj build`：vdir 撞名检测、routes.js 的 file 前缀、`-b` 参数消费；`oj-cert --days` 按天计算。
