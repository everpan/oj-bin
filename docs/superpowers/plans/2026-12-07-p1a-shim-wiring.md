# P1a 框架侧：worker 面接线 + heap 闸 + probe 补腿 + node shim 实施计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 交付 v0.1.150（P1a）：worker 面 serve/exec 接线（P0 台账必带四件）、heap 50% 前置闸、probe 补 spec 验收两腿、REQ-U3 node shim 全套（Rust ops + Buffer vendor + node:crypto/zlib shim + loader 映射 + probe-nodecompat）、devkit 解披露对齐。

**Architecture:** 接线沿 P0 裁决——WorkerManager 单例驻 serve ctx（跨代共享，generation 递增 + do_reload 清扫挂交接序列）；shim 走 P0 已冻结的映射契约（node: 精确 specifier → `ojshim:` 内嵌源短路、裸名仅在 resolve_bare 失败后回落、未承诺成员显式 throw）；Buffer vendor feross/buffer 单文件（MIT + provenance 头，vendor_sql_parser.js 先例）。

**Tech Stack:** deno_core 0.411、sha1/hmac/pbkdf2/cbc/aes/flate2（Cargo.lock 已有）、rc4 自写 ~30 行、serde_v8。

**Spec:** `docs/superpowers/specs/2026-12-06-engine-inruntime-design.md` §5.1（接线）/ §5.4（shim 契约冻结）/ §7.1（devkit P0-P1 列）/ P0 台账必带（heap 闸、probe 两腿、嵌套 worker、base_dir）。

## Global Constraints

- 版本 bump **v0.1.150**（oj/Cargo.toml + Cargo.lock + CHANGELOG 新节「v0.1.150（未发布）」；v0.1.149 保持未发布——仓内 v0.1.147 先例）。
- bootstrap.js 7-bit ASCII 红线（shim/胶水全走 lazy ESM 表 `BRIDGE_LAZY_ESM`，mod.rs:820 先例，ASCII 门禁在 mod_tests）。
- shim 承诺面 = 文档面：逐模块导出名清单（本计划 T3 冻结），未承诺成员 throw 文案逐字 `node:<mod>.<name> is not in oj's shim surface (see probe-nodecompat)`；api-manual.md:1052 现行「not available」文案行更新（crypto/buffer/zlib 迁出）。
- 既有两条 node: 报错契约兼容：ESM scheme 短路在 resolve_inner scheme 检查处（module_loader.rs:68 前侧）；CJS 裸名回落仅在 resolve_bare **失败后**（:767 is_node_builtin 处分流）——node_modules 命中优先于 shim（Node 语义保序）。
- 测试 --release、禁固定 sleep（deadline 轮询）、提交尾行裸行 `unix@vip.qq.com ai`、git add 只列本任务文件。
- 接线语义（P0 台账终审建议逐条）：`cfg.work` → WorkLimits 装配；sweep_generation 挂 do_reload 交接（旧任务池排空后、commit 前）；task worker 上下文的 base_dir 解析；**嵌套 worker 语义恢复**（worker isolate 内 new Worker 计入同 manager 配额——P0 临时报错的退役）；heap 50% 闸 = `min(max_message_bytes, heap/2)`（heap 为该 worker 生效限额；None 限额时仅 max_message_bytes）。

## Review Focus

1. **npm 网络不可达时的 vendor 降级**——期望：一次性 curl 失败即 BLOCKED 报告，不静默改手写 Buffer。→ T2 Step 2 显式失败路径。
2. **裸名 require('buffer') 撞 node_modules 同名包**——期望：node_modules 命中优先，shim 永不遮蔽。→ T3 测试 `bare_name_node_modules_wins`。
3. **ojshim: specifier 撞盘**——期望：内嵌命名空间不可被项目文件伪造（resolve 永不落盘、无 ?v=）。→ T3 测试 `ojshim_namespace_not_file_resolvable`。
4. **do_reload 清扫窗口**——期望：旧代 worker 在旧任务池排空后、commit 前被 terminate（忙者消息边界），新代 spawn 不受旧代名额占用。→ T5 测试 `reload_sweeps_old_generation`。
5. **heap 50% 闸对缺省配置的行为不变**——期望：缺省（256MiB heap + 128MiB msg）下闸值与 P0 完全一致（min(128MiB, 128MiB)=128MiB），存量行为零漂移。→ T6 测试 `default_config_gate_unchanged`。

---

### Task 1: 版本 bump + rc4 + node_compat Rust ops

**Files:**
- Modify: `oj/Cargo.toml`（version 0.1.150）+ `Cargo.lock`（同步）
- Modify: `CHANGELOG.md`（新节 v0.1.150（未发布），引用本 plan）
- Create: `src/bridge/node_compat.rs` + `src/bridge/node_compat_tests.rs`（`#[path]` 挂法）
- Modify: `src/bridge/mod.rs`（`pub mod node_compat;`）

**Interfaces:**
- Produces（T3 依赖，签名冻结）：
  - `node_compat::sha1(data: &[u8]) -> [u8; 20]`、`hmac(kind: HashKind, key: &[u8], data: &[u8]) -> Vec<u8>`、`pbkdf2_sync(kind: HashKind, pass: &[u8], salt: &[u8], iterations: u32, dklen: usize) -> Vec<u8>`、`aes_cbc_crypt(key: &[u8], iv: [u8; 16], data: &[u8], decrypt: bool) -> Result<Vec<u8>, String>`（padding 在 JS 层做——PKCS#7 留 JS，Rust 纯块运算）、`rc4(key: &[u8], data: &[u8]) -> Vec<u8>`（KSA+PRGA 自写）、`inflate_raw(&[u8]) -> Result<Vec<u8>, String>` / `deflate_raw(&[u8]) -> Vec<u8>`（flate2 raw）。
  - `HashKind { Md5, Sha1, Sha256 }`（md5/sha256 用 crypto.rs 已有 crate 路径同一套）。
  - 本任务不做 ops（op 包装在 T3 与映射一起，避免无消费者的 ops 进表）。
- [ ] **Step 1: 失败测试**：sha1 已知向量（`sha1("abc") = a9993e364706816aba3e25717850c26c9cd0d89d`）；hmac-md5/sha1/sha256 RFC 2202/4231 各一向量；pbkdf2-sha256 向量（iteration=1/2 各一，RFC 7914 §11 或自算固定值）；aes-128-cbc NIST SP 800-38A 向量（加解密往返）；rc4 已知向量（`RC4("Key","Plaintext") = bbf3163508c1`）；inflate/deflate 往返 + zlib 头载荷拒解（raw 语义）。
- [ ] **Step 2: 跑确认失败**（模块不存在）。**Step 3: 实现**（crypto.rs 的 md5/sha2 crate 引用同一套；rc4 逐字节 KSA/PRGA）。**Step 4: 全绿** `cargo test --release -p only-js node_compat`。**Step 5: Commit** `feat(shim): node_compat Rust 原语——sha1/hmac/pbkdf2/aes-cbc/rc4/zlib（v0.1.150 P1a）`（bump + CHANGELOG 同 commit）。

### Task 2: Buffer vendor + node:crypto/zlib shim 模块（JS 内嵌）

**Files:**
- Create: `src/bridge/shims/vendor_buffer.js`（feross/buffer 单文件 + provenance 头：版本、commit/tag、license MIT、拉取日期与 URL）
- Create: `src/bridge/shims/node_buffer_impl.js`（`export default Buffer` 门面：vendor 的 Buffer + 自包含改造）
- Create: `src/bridge/shims/node_crypto_impl.js`（承诺面导出，薄壳包 T3 的 ops）
- Create: `src/bridge/shims/node_zlib_impl.js`（inflateRawSync/deflateRawSync 薄壳）
- Modify: `src/bridge/mod.rs`（`BRIDGE_LAZY_ESM` 追加四文件——shim 大文件走 `new_computed` include_str!，impl 门面小文件走 `ascii_str_include!`；**先例 mod.rs:820-845**）

**Interfaces:**
- Produces（T3 依赖）：四文件的 ext: specifier：`ext:bridge_ext/shims/vendor_buffer.js`、`ext:bridge_ext/shims/node_buffer_impl.js`、`ext:bridge_ext/shims/node_crypto_impl.js`、`ext:bridge_ext/shims/node_zlib_impl.js`。
- **承诺面（冻结，= 文档面）**：
  - `node:buffer`：Buffer（feross 全量导出面：Buffer.from/alloc/allocUnsafe/concat/isBuffer/isEncoding/byteLength/prototype 读写族）
  - `node:crypto`：`createHash(algo)`（md5/sha1/sha256；update/digest('hex'|'base64'|buffer)）、`createHmac(algo, key)`（同三 algo）、`pbkdf2Sync(password, salt, iterations, keylen, digest)`、`randomBytes(n)`（复用既有 op_crypto_random）、`createCipheriv(algo, key, iv)` / `createDecipheriv`（`aes-128-cbc`/`aes-192-cbc`/`aes-256-cbc`/`rc4`；update/final，PKCS#7 padding JS 层，rc4 无 iv 且无 padding）
  - `node:zlib`：`inflateRawSync(data)` / `deflateRawSync(data)`
- Buffer 自包含改造：vendor 源对 `process` 的引用改为本地退化（探测 `globalThis.process?.version?.` 失败即走 fallback 分支——feross 内建 kMaxLength 分支，改动点在文件头 provenance 下方集中标注）。
- [ ] **Step 1: 失败测试**（node_compat_tests.rs 加 JS 侧组）：Buffer 基本面（from/alloc/concat/slice/writeUInt32LE/readUInt32LE 往返）；crypto 面在 T3 接 ops 后才能测——本任务只测 Buffer + zlib（zlib 经 flate2 直接可用？不行——zlib impl 也要 op…… zlib impl 薄壳调 op_nc_inflate，op 在 T3。**本任务测试范围 = Buffer vendor 面 + 模块可加载性**（`import('ext:bridge_ext/shims/node_buffer_impl.js')` 经 loadExtScript 通道验证非空导出）。crypto/zlib 行为测试归 T3。
- [ ] **Step 2: vendor 拉取**（显式失败路径）：`curl -sL https://registry.npmjs.org/buffer/-/buffer-6.0.3.tgz` → 解包 index.js + LICENSE → 加 provenance 头 → 落 vendor_buffer.js；**网络不可达/校验失败 → 报 BLOCKED**（禁静默手写 Buffer）。版本 pinned 6.0.3（feross 稳定线，officecrypto 兼容面足）；LICENSE（MIT）全文附文件头。
- [ ] **Step 3: 实现**（门面 + 自包含改造 + lazy ESM 注册）。**Step 4: 绿 + 全量** `-p only-js`。**Step 5: Commit** `feat(shim): Buffer vendor（feross 6.0.3）+ node:crypto/zlib shim 门面（v0.1.150 P1a）`。

### Task 3: loader 映射契约 + ops 包装

**Files:**
- Modify: `src/bridge/module_loader.rs`（resolve_inner scheme 检查处 node: 短路；resolve_bare 失败后裸名回落；`ojshim:` specifier 的 load 分支返回内嵌源）
- Create: `src/bridge/node_compat.rs` 追加 ops（`op_nc_digest`、`op_nc_hmac`、`op_nc_pbkdf2`、`op_nc_cipher`、`op_nc_random`、`op_nc_zlib`——按 T1 原语聚合，参数/返回 serde 形态）
- Modify: `src/bridge/mod.rs`（extension! ops 表追加）
- Modify: `src/bridge/bootstrap.js`（不改——shim 不进 bootstrap ESM 静态图；`ext:core/ops` import 在 shim impl 文件头做，lazy ESM 通道可达 ops——**实现前先验证**：loadExtScript classic 通道看不到 lazy ESM（mod.rs:837 注释），而 shim impl 是 ESM 文件经 createLazyLoader 拉取，`import { op_x } from "ext:core/ops"` 在该通道可用性需实测；不可用则 fallback = ops 经 `globalThis.__ojShimOps` 由 bootstrap 挂桥（bootstrap 已在静态图可达 ops）——二选一，报告写明）
- Test: `src/bridge/module_loader_tests.rs` + `src/bridge/node_compat_tests.rs`

**Interfaces:**
- Produces: 映射行为（冻结文案）：
  - `import 'node:crypto'` / `require('node:crypto')` → `ojshim:node:crypto`（无 ?v=）
  - `require('buffer')` 且 node_modules 全程未命中 → 回落 `ojshim:node:buffer`；node_modules 有同名包 → 命中包（**保序**）
  - 未承诺成员：`import * as z from 'node:zlib'; z.gzipSync` → throw 逐字 `node:zlib.gzipSync is not in oj's shim surface (see probe-nodecompat)`（白名单对象，Proxy 或 get 陷阱实现）
  - 未映射内建（`node:fs`）→ 现状报错文案不变（:68/:756 两条契约原样）
- [ ] **Step 1: 失败测试**：`node_precise_specifier_maps_to_shim`（import node:crypto 可用 createHash 且 md5('abc') hex 正确）；`bare_name_node_modules_wins`（temp root 造 node_modules/buffer 包 → require('buffer') 命中包标志文件而非 shim）；`bare_name_falls_back_to_shim`（无 node_modules → shim Buffer）；`ojshim_namespace_not_file_resolvable`（`import('ojshim:node:crypto')` 直接显式拒绝——命名空间只由映射层内部产生）；`uncommitted_member_throws_frozen_copy`（node:zlib.gzipSync 文案逐字）；`unmapped_builtin_error_unchanged`（node:fs 两条契约文案不变）；crypto 行为腿（createHash('sha1') 向量 / createCipheriv aes-128-cbc 加解密往返 / rc4 向量 / pbkdf2Sync 向量 / randomBytes 长度）；zlib 腿（inflateRawSync/deflateRawSync 往返）。
- [ ] **Step 2: 确认失败**。**Step 3: 实现**（映射表数据化——`const SHIM_SURFACE: &[(&str, &str)]`；`resolve_worker_entry`/其余路径不受影响）。**Step 4: 全量绿**。**Step 5: Commit** `feat(shim): loader 映射契约——node: 短路/裸名回落/白名单 throw（v0.1.150 P1a）`。

### Task 4: probe-nodecompat 探针

**Files:**
- Modify: `oj/src/probe_cmd.rs`（注册 `nodecompat` ProbeFn）+ `oj/src/probe_cmd_tests.rs`

**Interfaces:**
- Produces: `nodecompat` 探针（裸跑），腿：承诺面逐项（crypto 6 成员 + buffer 基本面 + zlib 2 成员，向量断言）；未承诺成员 throw 文案命中；裸名回落 + node_modules 优先两路径；Buffer 无 process 依赖（temp 项目内不设 process 环境 import buffer 成功）。metrics：`{surface_ok: n, vectors_ok: n}`。
- [ ] **Step 1: 失败测试**：`probe_nodecompat_legs_pass`（直调 ProbeFn）。**Step 2: 确认失败**。**Step 3: 实现 + probe_defs 注册**。**Step 4: 全量 + 冒烟** `./bin/oj probe runtime`（四探针 pass）。**Step 5: Commit** `feat(probe): probe-nodecompat——shim 承诺面验收（REQ-U3/U8，v0.1.150 P1a）`。

### Task 5: worker 面 serve/exec 接线（P0 台账必带四件）

**Files:**
- Modify: `oj/src/app.rs`（两处 `work: None` → ctx 注入的 manager；装配 WorkLimits::from_cfg(&cfg.work, js_heap_limit)）
- Modify: `oj/src/serve_cmd.rs`（serve 启动 ctx 建单例 WorkerManager（make 闭包 = 该代装配的 Bridge make）；do_reload 交接序列挂 `manager.bump_generation() + sweep_generation(new_gen)`——位置：旧任务池 shutdown_and_join 之后、App swap 之前（:573 附近对齐点）；超上限报错文案不变）
- Modify: `oj/src/exec_cmd.rs` + oj test 装配点（`oj exec`/`oj test` 的 Bridge make 处建 manager 注入——**锚点自查**：grep exec_ext.rs/test 侧 Bridge 构造，报告写明接线位置）
- Modify: `src/bridge/work_pool.rs`（嵌套 worker 语义：worker isolate 的 op_work_new 无 ModuleCtx 时 base_dir 回落 = 该 worker entry 的目录（spawn 时已知）——退役 P0 临时报错；heap 闸若 T6 未先行此处留 TODO 顺序无所谓——**heap 闸在 T6**）
- Test: `oj/src/app_tests.rs` / `serve_cmd_hot_reload_tests.rs` 邻位 + work_pool_tests

**Interfaces:**
- Produces: serve/exec/test 三形态 `new Worker` 可用；reload 换代清扫；嵌套 worker 计入同 manager 配额。
- [ ] **Step 1: 失败测试**：`serve_wiring_new_worker_usable`（装配后 handler 内 new Worker + post/recv 往返——照 app_tests 既有装配测试形态）；`exec_wiring_new_worker_usable`（exec 路径）；`reload_sweeps_old_generation`（gen1 spawn → do_reload → 旧 worker 在途 post 落 terminated、新代 spawn 名额独立）；`nested_worker_shares_quota`（worker entry 内 new Worker → 成功且 manager.live() 计入、超 max_workers 同报错）；`task_worker_base_dir_resolves`（task 上下文（无模块目录）spawn 以 task 文件目录为锚——若 task 侧 RequestInfo 无目录可携，则锚点= entry 目录回落路径的测试）。
- [ ] **Step 2: 确认失败**。**Step 3: 实现**。**Step 4: 全量 `-p only-js` + `-p oj`（含 hot_reload 组）**。**Step 5: Commit** `feat(work): worker 面 serve/exec 接线——ctx 单例/换代清扫/嵌套配额（v0.1.150 P1a）`。

### Task 6: heap 50% 前置闸 + probe 补 spec 验收两腿

**Files:**
- Modify: `src/bridge/work_pool.rs`（op_work_post 的 overweight 判定改 `min(max_message_bytes, heap/2)`——heap= 该 worker 生效限额（句柄表存）；None 限额 → 仅 max_message_bytes；错误信封 message 带 got/limit 数字；WorkCfg 文档注释同步）
- Modify: `oj/src/probe_cmd.rs`（worker 探针追加两腿：**OOM 回收腿**（spawn heapLimitBytes=1MiB（下限 32MiB 以上用 64MiB）+ 投递深嵌套大 JSON → kind=oom → isolate 丢弃 → manager 可继续 spawn；断言主进程存活即本测试通过本身）+ **主 loop 延迟腿**（spawn 10s 死循环 worker（budget 15s）后，探针自身 runtime 以 20ms 间隔 tick 计最大 tick 延迟，10s 后 terminate；metrics 记 max_tick_ms；verdict pass 判据 = max_tick_ms < 500））
- Test: work_pool_tests + probe_cmd_tests

**Interfaces:**
- Produces: 闸语义（缺省配置行为不变——`default_config_gate_unchanged`：256MiB heap + 128MiB msg → 闸仍 128MiB）；probe-worker 六腿。
- [ ] **Step 1: 失败测试**：`heap_half_gate_blocks_early`（heap 64MiB + msg 128MiB 缺省 → 40MiB 消息被拒 overweight）；`default_config_gate_unchanged`（缺省下 127MiB 过、129MiB 拒——用小数缩小版：WorkCfg 手工等比构造，判定逻辑一致性）；`probe_worker_oom_leg` / `probe_worker_main_loop_latency_leg`（直调 ProbeFn 或腿函数）。
- [ ] **Step 2: 确认失败**。**Step 3: 实现**。**Step 4: 全量 + 冒烟**。**Step 5: Commit** `feat(work): heap 50% 前置闸 + probe oom/延迟腿（spec §5.1 验收补全，v0.1.150 P1a）`。

### Task 7: devkit 对齐 + CHANGELOG + 收口门禁

**Files:**
- Modify: `docs/devkit/api-manual.md`（Worker 章「未接线」披露改为可用态 + shim 承诺表（三模块逐成员）+ :1052 现行文案行更新（crypto/buffer/zlib 迁出 not-available，其余保持）+ `work:` 段生效说明 + heap 闸语义）
- Modify: `docs/devkit/SKILL.md`（陷阱：裸名 require('buffer') 何时拿 shim（node_modules 优先）；未承诺成员 throw 指路 probe；busy 重试口径不变；worker 现已可在 serve/exec 使用）
- Modify: `docs/devkit/scenarios.md`（shim 使用场景一篇：officecrypto 类依赖的 vendor 态度——shim 面即承诺面）
- Modify: `docs/devkit/README.md`（v0.1.150 条目）
- Modify: `CHANGELOG.md`（v0.1.150 段按实际落地修订全量）
- [ ] **Step 1**: 四件对齐（照 devkit README 版本同步要求；错误/限制表逐条）。**Step 2**: `cargo xtask build` + `cargo test --release -p xtask`（契约用例绿）。**Step 3**: 门禁 `cargo fmt --check` + `cargo clippy --release --workspace --all-targets -- -D warnings` + `cargo test --release --workspace`（`set -o pipefail`）。**Step 4**: Commit `docs(devkit)+chore(v0.1.150): P1a 收口——shim 承诺表/worker 接线解披露/门禁`。
