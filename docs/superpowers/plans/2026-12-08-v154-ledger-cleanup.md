# v0.1.154：遗留台账清理 实施计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 消除 P0–P4 各期遗留台账中的实际隐患（cdp.rs 两处资源隐患 + worker 直测缺口 ×2）与卫生项（8 处 .tmp 误提交、global.d.ts 类型缺口、blob-guide 收编、注释过时 ×2、growRet 死键），收口 v0.1.154。

**Architecture:** cdp.rs 双修为真代码修复（FrameBuffer 容量归还 + 扫描游标；pending 无应答滞留 = 取消墓碑 FIFO capped，照 blob already-finished 先例）；其余为测试补腿/类型/文档/git 卫生。

**Spec:** 各期台账（progress.md 已随工作区清理——本计划即台账清单的执行版，逐项列出裁决来源）。

## Global Constraints

- 版本 bump **v0.1.154**（oj/Cargo.toml + Cargo.lock + CHANGELOG 新节）。
- 维持既有 defer 裁决不翻案：rpc 超时竞态残留（有界自愈）、ensure_session/create_tab 去重（外观）、WS 超大帧缓冲（受信对端）、port 两处不可达早退、finish 后 sidecar 孤儿（概率极低）——本计划不触碰。
- bootstrap.js / lazy ESM 7-bit ASCII；测试 --release；deadline 轮询；尾行裸行 `unix@vip.qq.com ai`；git add 只列本任务文件。

## Review Focus

1. **FrameBuffer 容量归还时机**——期望：buf 空且 capacity 超阈值（如 8MiB）时重置，避免 256MiB PDF 后 reader 永驻数百 MiB；**不能**在有半条残留时重置（丢数据）。→ T1 测试两腿。
2. **扫描游标正确性**——期望：跨 next_message 调用保留游标（消除 O(n²)），NUL 仍在完整消息内命中；游标回退边界（消息边界对齐）。→ T1 测试（多条长消息顺序解析）。
3. **取消墓碑 FIFO 的淘汰语义**——期望：cap（1024）淘汰后迟到响应按未知 id 丢弃（不复活槽位）；墓碑不影响正常 id 复用（单调 seq 下不复用——P0 已钉）。→ T1 测试。
4. **worker 直测腿的真实性**——期望：worker entry 内调 chrome.*/blob.readChunks 断言行为（非 typeof 冒烟）；chrome 腿 env-gated OJ_TEST_CHROME。→ T1 两腿。
5. **.tmp 清理不误伤**——期望：恰好 8 个已跟踪 .tmp 删除，无其他文件被动。→ T2 git status 断言步。

---

### Task 1: cdp.rs 隐患双修 + worker 直测腿 + growRet 清理

**Files:**
- Modify: `src/bridge/cdp.rs`（FrameBuffer 容量归还 + 扫描游标；pending 取消墓碑 FIFO）
- Modify: `oj/src/probe_cmd.rs`（growRet 死键删除）
- Test: `src/bridge/cdp_tests.rs`（帧层/墓碑单测 + worker 直测腿 ×2）

**Interfaces:**
- Produces: FrameBuffer 容量/游标语义（内存有界）；墓碑 FIFO cap 1024（照 blob already-finished 先例形态）。
- [ ] **Step 1: 失败测试**：
  - `frame_buffer_capacity_reclaimed_after_large_message`（喂 >8MiB 单消息解析完 → 内部容量回落后再喂常规消息正常；断言容量字段/`Vec::capacity` 经测试可见口径）
  - `frame_buffer_cursor_no_rescan`（两条 1MiB 消息拼接喂入 → 解析正确；游标语义经 O(n²) 反证不可直接断言——以「跨调用保留扫描位」的实现 + 顺序解析正确性钉行为）
  - `cancelled_entry_tombstone_drops_late_reply`（post → awaiter 取消 → 迟到响应携带同 id → 响应被丢、槽位无复活；墓碑 FIFO cap 后最早墓碑淘汰）
  - `worker_chrome_evaluate_leg`（#[ignore] + OJ_TEST_CHROME：worker entry 调 chrome.navigate/evaluate 断言行为值）
  - `worker_blob_chunks_leg`（worker entry 调 blob.readChunks 往返断言——LocalBlob 装配，非 env-gated）
- [ ] **Step 2: 确认失败**。**Step 3: 实现**。**Step 4: 全量 `-p only-js` + fmt/clippy + 真腿**。**Step 5: Commit** `fix(chrome): FrameBuffer 容量归还/扫描游标/取消墓碑 + worker 直测腿 + growRet 清理（v0.1.154）`（bump+CHANGELOG 同 commit）。

### Task 2: git 卫生 + 类型 + 文档对齐

**Files:**
- Delete: 8 个已跟踪 .tmp（`git ls-files | grep -E '\.tmp$'` 精确清单，git rm）
- Modify: `sample/global.d.ts`（补 putStream 四方法 / readChunks / writeChunks / chrome.* 四原语 / sheet 桩类型——照已发布 devkit API 口径）
- Modify: `docs/devkit/blob-guide.md`（收编 putStream 族 + readChunks/writeChunks + 8MiB/already-finished 语义——api-manual §6 为准）
- Modify: `docs/devkit/scenarios.md`（:5846 验证注释过时修正）
- Modify: `CLAUDE.md`（ASCII 红线行补 lazy ESM 编译期生效半句——**单独 commit**，用户可见指令文件，摘要中显式标注）
- Test: 无新逻辑——既有测试回归即可
- [ ] **Step 1: 现状断言**：`git ls-files | grep -cE '\.tmp$'` == 8（不多不少）。**Step 2: git rm 八件 + 提交**（独立 commit `chore: 清理 8 处历史误提交 .tmp 残留`）。**Step 3: 类型 + 文档提交**（`chore(types)+docs: global.d.ts 补 P1a-P4 面/blob-guide 收编/注释对齐`）。**Step 4: CLAUDE.md 单独 commit**（`docs(claude): ASCII 红线补 lazy ESM 编译期生效说明`）。**Step 5: 全量回归**。

### Task 3: CHANGELOG + 收口门禁

**Files:**
- Modify: `CHANGELOG.md`（v0.1.154 段终稿：cdp 双修/worker 腿/清理/类型）
- [ ] **Step 1**: CHANGELOG 终稿。**Step 2**: fmt/clippy + workspace 全量 + 冒烟七探针。**Step 3: Commit** `chore(v0.1.154): 收口门禁`。
