# P2 框架侧：probe-wasm + blob chunk 通道 + probe-channel 实施计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 交付 v0.1.151（P2 框架侧）：REQ-U4 probe-wasm（wasm 装载验收 + 边界登记）、REQ-U5 收口（blob chunk 写侧 ops + readChunks/writeChunks helper + probe-channel 50MB 级验收）、台账升级项（pbkdf2 keylen 闸）。

**Architecture:** wasm 是 V8 内建零框架代码——探针手工构造最小 wasm 二进制验证装载/实例化/线性内存；chunk 通道 = put_stream 族（ABI 10 已有 trait，本计划补 4 个薄 op + bootstrap 方法）+ lazy ESM helper（readRange 分块读 / 流式上传分块写）；probe-channel 用 LocalBlob（temp 目录，裸跑）+ heapBudget 代理判据（runtime 限 128MiB 跑 48MiB 往返不触 heap guard = 峰值 < 2× 的诚实代理）。

**Tech Stack:** deno_core 0.411、flate2 无关、手工 wasm 字节（~40B 规范模块）。

**Spec:** `docs/superpowers/specs/2026-12-06-engine-inruntime-design.md` §5.5/§5.6（U4/U5）、§5.9（探针表）、§6（P2 分期）。

**范围裁决**：pdf-ops/pdf-read/pdf-convert 三面迁移与 pdfium 单飞消费模式属 oj-office 另轨（同 P1a 口径）；本计划只做框架侧。台账升级项兑现：pbkdf2 keylen 闸（P2 = 外部输入遇 shim 面的时点，1MiB 上限）。

## Global Constraints

- 版本 bump **v0.1.151**（oj/Cargo.toml + Cargo.lock + CHANGELOG 新节；149/150 未发布留存）。
- bootstrap.js 新增必须 7-bit ASCII（守卫在）；lazy ESM 同样编译期 ASCII 门禁（P1a 实测 § 触发 compile fail）。
- wasm 边界（登记不启用）：heap guard 不覆盖 wasm backing store；`--wasm-max-mem-pages` 是进程级 flag（影响全进程）——设计定案「登记为边界，不预防性启用」。
- probe-channel 裸跑（LocalBlob + temp 目录；spec 环境依赖列的「需 blob 后端 → skip」在框架内不触发——LocalBlob 恒可用；skip 管道留给未来 s3 探针）。
- V8 峰值 < 2× 的验收代理：探针 runtime heapLimit = 128MiB，往返 48MiB 不触 heap guard 即 pass（metrics 记 heap_limit/heap_fired）。
- 测试 --release、deadline 轮询、提交尾行裸行 `unix@vip.qq.com ai`、git add 只列本任务文件。

## Review Focus

1. **手工 wasm 字节的规范正确性**（section 顺序/LEB128 长度）——期望：instantiate 真过 + run()===42，字节以 WebAssembly 规范手工推导并注释逐段释义。→ T1 测试腿本体。
2. **put_stream_chunk 大小上限缺失**（trait 层无 chunk 尺寸约束）——期望：op 层给上限（如 8MiB/笔，超限 Err 冻结文案）防单笔巨分配进 LocalBlob 临时文件路径。→ T2 测试 `put_stream_chunk_over_limit_rejects`。
3. **heapBudget 代理的有效性**——期望：判据绑「heap guard 未触发」（fired 标志可观测），非「跑完没崩」；跑完没崩在无 heapLimit 时是永真。→ T3 probe_channel 实现核查点。
4. **chunk helper 的 short-read 终止**（readRange 尾块短读即 EOF）——期望：读到短块（< chunkBytes）即停，不多读一轮空 range。→ T2 测试 `read_chunks_stops_on_short_read`。
5. **put_stream_finish 后 abort 的语义**（finish 转 key 后 abort 应报错，不复写已转正对象）——期望：finish 后 abort → Err 且 key 内容完好。→ T2 测试 `abort_after_finish_is_error_and_key_intact`。

---

### Task 1: 版本 bump + probe-wasm

**Files:**
- Modify: `oj/Cargo.toml`（0.1.151）+ `Cargo.lock` + `CHANGELOG.md`（新节 v0.1.151（未发布））
- Modify: `oj/src/probe_cmd.rs` + `oj/src/probe_cmd_tests.rs`

**Interfaces:**
- Produces: `wasm` 探针（裸跑）注册进 probe_defs（第五位）。腿：①手工最小 wasm 二进制（返回 42 的导出函数 run；字节常量数组 + 逐段注释释义：magic/version/type(01 04 01 60 00 01 7f)/func(03 02 01 00)/export(07 07 01 03 "run" 00 00)/code(0a 06 01 04 00 41 2a 0b)——以 WebAssembly 规范手工推导，实现者须自证字节正确（instantiate 通过即证））→ `WebAssembly.instantiate` → `run()===42`；②`WebAssembly.Memory({initial:1}).grow(1)` → buffer.byteLength === 2 页（线性内存面）。metrics：`{wasm_bytes, exports_ok, mem_pages}`。
- [ ] **Step 1: 失败测试** `probe_wasm_legs_pass`（直调 ProbeFn，verdict==Pass + metrics 键）+ probe_defs 注册断言（既有表名单测试同步）。**Step 2: 确认失败**。**Step 3: 实现**。**Step 4: 全量 `-p oj` + fmt/clippy + 冒烟**（五探针 pass exit 0）。**Step 5: Commit** `feat(probe): probe-wasm——wasm 装载/线性内存验收（REQ-U4，v0.1.151 P2）`（bump + CHANGELOG 同 commit）。

### Task 2: blob chunk 写侧 ops + readChunks/writeChunks helper

**Files:**
- Modify: `src/bridge/blob.rs`（4 个 op：`op_blob_put_stream_open/chunk/finish/abort`，薄包 `backend_named` + trait；**op_blob_put_stream_chunk 加 8MiB/笔上限**，Err 文案逐字 `blob put_stream_chunk: chunk exceeds 8MiB limit`）
- Modify: `src/bridge/mod.rs`（ops 表追加 4 op）
- Modify: `src/bridge/bootstrap.js`（blob global 追加 4 方法，ASCII：`putStreamOpen(key, ct?) -> uploadId` / `putStreamChunk(uploadId, bytes)` / `putStreamFinish(uploadId)` / `putStreamAbort(uploadId)`）
- Create: `src/bridge/blob_chunks_impl.js`（lazy ESM，`BRIDGE_LAZY_ESM` 注册，specifier `ext:bridge_ext/blob_chunks_impl.js`；`export function readChunks(key, opts)`（{chunkBytes 默认 4MiB} → {next(): {done, value}} 迭代器形态，短读即停）+ `export function writeChunks(key, chunks, opts)`（逐笔 putStreamChunk + finish，返回 {bytes}）；内部走 globalThis.blob 既有方法）
- Modify: `src/bridge/mod.rs`（BRIDGE_LAZY_ESM 追加）
- Test: `src/bridge/blob_tests.rs` 邻位（或 node_compat_tests 形态新文件）+ lazy 通道 JS 测试

**Interfaces:**
- Produces（T3 依赖）：helper 两函数（ext: specifier + JS 签名）；blob global 四方法；8MiB 笔上限冻结文案。
- [ ] **Step 1: 失败测试**：`put_stream_chunk_over_limit_rejects`（8MiB+1 → Err 逐字）；`abort_after_finish_is_error_and_key_intact`（finish 后 abort → Err，key 可 get 且内容原样）；`read_chunks_stops_on_short_read`（7MiB 载荷 + 4MiB chunk → 两块：4MiB + 3MiB，第三块 done）；`write_chunks_roundtrip_streaming`（writeChunks 3 笔 + readChunks 全量 + 滚动校验和相等）；`blob_global_methods_present`（bootstrap 四方法冒烟）。**Step 2: 确认失败**。**Step 3: 实现**。**Step 4: 全量 `-p only-js` + fmt/clippy**。**Step 5: Commit** `feat(blob): chunk 通道——put_stream ops/bootstrap 方法/readChunks·writeChunks helper（REQ-U5，v0.1.151 P2）`。

### Task 3: probe-channel + pbkdf2 keylen 闸（台账升级项）

**Files:**
- Modify: `oj/src/probe_cmd.rs` + `oj/src/probe_cmd_tests.rs`（`channel` 探针）
- Modify: `src/bridge/node_compat.rs` + `src/bridge/node_compat_tests.rs`（op_nc_pbkdf2 keylen 闸）

**Interfaces:**
- Produces: `channel` 探针（第六位，裸跑）：LocalBlob（temp dir）装配 → helper writeChunks 48MiB（4MiB×12 笔）→ readChunks 全量 → 滚动校验和相等 → **heapBudget 判据：探针 runtime heapLimit=128MiB 且 heap guard 未触发**（fired 标志可观测——探针侧 JsRuntime 构造带 create_params + 回调，fired=false 即 pass；metrics `{bytes:48MiB, chunk_bytes:4MiB, heap_limit:134217728, heap_fired:false}`）。判据绑 fired 标志（非「跑完没崩」——无 heapLimit 的跑通是永真）。
- pbkdf2 闸：`keylen > 1MiB (1048576)` → Err 冻结文案 `pbkdf2: keylen exceeds 1MiB limit`（op 层 + 门面镜像，照 T3(P1a) 门禁双写先例）；测试 `pbkdf2_keylen_over_limit_rejects`（op 直呼 + 门面腿各一）。
- [ ] **Step 1: 失败测试**：`probe_channel_roundtrip_within_heap_budget`（直调 ProbeFn）+ `pbkdf2_keylen_over_limit_rejects`。**Step 2: 确认失败**。**Step 3: 实现**。**Step 4: 全量两包 + fmt/clippy + 冒烟**（六探针 pass exit 0）。**Step 5: Commit** `feat(probe)+feat(shim): probe-channel 48MiB heapBudget 验收 + pbkdf2 keylen 闸（REQ-U5，v0.1.151 P2）`。

### Task 4: devkit + CHANGELOG + 收口门禁

**Files:**
- Modify: `docs/devkit/api-manual.md`（blob 章补 putStream 族四方法 + helper 用法 + 8MiB 笔上限文案行；wasm 限制行：`WebAssembly` 可用但 heap guard 不覆盖 wasm backing store——大 wasm 线性内存靠 `work:` heapLimit 与消费侧自律；`--wasm-max-mem-pages` 进程级 flag 登记不启用；probe 表补 wasm/channel 六探针；pbkdf2 keylen 1MiB 行）
- Modify: `docs/devkit/SKILL.md`（陷阱：大件走 blob chunk helper 不整包 get/readRange 一口吞；wasm 线性内存不计 heap guard；pbkdf2 keylen 1MiB 上限）
- Modify: `docs/devkit/scenarios.md`（场景：50MB 级 blob 分块读写骨架——helper 用法 + 滚动校验和模式）
- Modify: `docs/devkit/README.md`（v0.1.151 条目）
- Modify: `CHANGELOG.md`（v0.1.151 段终稿）
- [ ] **Step 1**: 四件对齐。**Step 2**: `cargo xtask build` + `cargo test --release -p xtask` 绿。**Step 3**: `cargo fmt --check` + `cargo clippy --release --workspace --all-targets -- -D warnings` + `cargo test --release --workspace`（set -o pipefail）+ 冒烟六探针。**Step 4: Commit** `docs(devkit)+chore(v0.1.151): P2 收口——chunk 通道/wasm 边界/六探针`。
