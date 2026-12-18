# 设计：supervisor 模式「force reload = 恒物理换代 + manifests 锁 diff」——模块安装免手动重启

日期：2026-12-19
状态：设计评审通过（架构/运维/配置三方评审完成，触发方式裁决为方案 A）
范围：oj-bin（supervisor 路径）。ojm-platform 侧 reloadAndAssert 判定修复（需求 3）不在本仓，另行处理。

## 意图与背景

模块安装（ojm install）落盘 dist 树 + manifests.yaml 后，新代码是否生效取决于 worker 进程是否换代。
现状三种形态不一致：

- **单进程热更分支**（OJ_SUPERVISOR=off）：`do_reload` 有 manifests 锁 diff（`locks_changed`/`lock_diff`，
  `oj/src/serve_cmd/hot_reload.rs:492-520`），装模块即进程内影子换代——已工作。
- **DSN supervisor 模式**（`-c mysql://...`）：force reload 恒物理换代（`oj/src/supervisor/rollout.rs:328`
  `effective_same` 恒 false）——已工作。
- **YAML supervisor 模式**（`-c config.yaml`）：`apply_patch` 只 diff config 文档，不 diff manifests 锁 →
  装模块被判 unchanged → force 也只推代际号、不物理换代 → 旧代码继续服务，必须手动重启。**缺口。**

本设计补齐 YAML supervisor 缺口，并把 force 语义统一为「恒物理换代」，使
`POST {base}/_system/config?force=1`（或特权 JS `server.reloadConfig(true)`，进程内直调、不经 nginx）
成为**通用的「重启业务子进程」接口**：安装器装完调一次即生效，消除手动重启。

架构前提（已存在，本设计零新增）：`oj serve` 默认 supervisor/worker 形态——主进程只持监听 socket +
编排换代，业务逻辑全在 worker 子进程；N+1 滚动换代（新 worker 继承 FD → Ready → 排空旧 worker；
调用方槽最后替换且先答完 HTTP；任务闸停/放；每槽 3 次重试、失败整代回滚；unix FD 传递 /
windows 命名管道 + Job 对象）。

## 目标

1. supervisor `apply_patch` 检测 manifests 锁变化（装/卸/升级模块）→ 触发物理滚动换代，
   `applied` 含 `±name@ver`（YAML 与 DSN 两分支都要）。
2. force=true ⇒ 恒物理换代：YAML 模式即使 doc 与锁均未变也 roll（纯回收语义）；DSN 模式本就如此，不变。
3. 响应契约收敛：装模块后 force reload 返回
   `{ unchanged:false, applied:["+office@0.1.5"], generation 推进 }`——与单进程 HTTP 侧形状一致，
   ojm 模板断言（按 op 符号解析）材料到位。**HTTP 形状不新增键**（workers 清单仅存在于 supervisor
   内部 ApplyResp body 与 `GET _system/config` 已有的 workers[] 输出，见评审裁决 #5）。

## 非目标

- **文件 watcher 自动换代**（监视 manifests 落盘即滚）——否决：安装是分步写盘，watcher 会在装到一半时
  滚到半成品；API 触发把原子性责任交给调用方，机制更简单、无去抖/稳定校验负担。
- **独立 restart 动词**（评审方案 B）——裁决不采用；force 统一即接口。
- **单进程（OJ_SUPERVISOR=off）与 dev(TS) 模式变更**——已满足，不动。
- **platform/fs 特权段热更**——红线不动（`rollout.rs:246-257` 特权段回退逻辑保留）。
- **ojm 侧 reloadAndAssert 判定修复**（用户贴文需求 3）——在 ojm-platform 仓做。

## 反目标（明确不是本设计要解决的）

- 换代**不是**「运行期坏模块」的防护网：装配成功但运行期崩的模块照旧可能打崩 worker
  （respawn 3 次 → supervisor 退出）——与手动重启等价，维持既有边界。
- 不改变 WS 长连接在 Drain 下的语义（现状即断线重连；上线前实测一次并登记文档）。

## 约束（红线与既有契约）

- **unchanged=true 幂等成功契约保持**：非 force 且 doc 与锁双双未变 → short-circuit 200 unchanged，
  不 roll（`docs/devkit/SKILL.md` v0.1.123 契约）。
- 存活 worker ≤ N+1、调用方槽最后、每槽 3 次重试、失败整代回滚——`roll_slots` 本体零改动。
- **staged CAS 合并语义不变**：空 patch reload 合并 DSN 表 staged 段；文档登记「force 会连带提交 staged」。
- 特权段（platform/fs）禁热更与 `pending_reported` 去重逻辑（`rollout.rs:260`）不动。
- **半成品契约**：调用方须在文件全部落盘后调 reload；装配失败自动回滚旧代并返回 500，服务不断。
- 默认超时：`drain_timeout=30s`、`rollout_timeout=60s`（`src/config.rs:1911`）；最坏换代时长 ≈
  N×(Ready + drain)，N 大时调小 drain 或低峰执行（写入 runbook/文档）。

## 实现要点（已裁决部分）

1. **Supervisor 新增锁基线**：boot 时由 cfg mounts resolve 一次（复用 `release_locks`）；
   换代成功后更新为候选锁（与 doc/cfg/target_workers 同一同步段，`rollout.rs:357-361` 附近）。
   boot 期基线 resolve 失败取 **best-effort**：warn + 空基线，不拒启动——首次 reload 锁 diff
   自然自愈（空基线 → 全量 `+name@ver` 误报一次，可接受）。
2. **apply_patch 两分支均在 config diff 后追加 manifests 锁 diff**：
   - YAML：`load_with_extra` 重读盘上 doc 后，对 candidate cfg 调 `release_locks` 得 new_locks；
     `locks_changed(self.locks, new_locks)` → `lock_diff(merged_old, merged_new)` 追加进 `diff.0`（applied）。
   - DSN：同口径，**candidate cfg 先 `fold_cli_mounts` 再 `release_locks`**——boot 基线（`supervisor/mod.rs:264`
     fold 过）与 YAML 分支 candidate（`rollout.rs:267` fold 过）都含 CLI 挂载折叠，DSN 不 fold 会使
     锁路径键不一致 → locks_changed 恒真、applied 吐成对假 `±name@ver`。
   - **锁快照排除 URL api 挂载**：`resolve_mounts` 对 URL 挂载走 `mount_fetch::materialize`
     （缓存命中也重算整包 sha256，新版本 = 阻塞下载）——不得进持 global_lock、跑在 supervisor
     主事件循环上的 `apply_patch` 临界区。URL 内容以 doc 锚定，doc diff 本就触发换代，排除不损失
     主路径检测力（URL 重发布且 doc 未变不自动检测，登记文档）。
   - **锁快照排除 TS 挂载**（`release_locks` 既有行为）：dev TS 走 per-request mtime 失效 +
     notify 热重载，本不需换代。
   - unchanged 判定扩为：diff 三清单 + 锁变化全空。
3. **force 语义一行**：`effective_same = !force && !self.dsn_mode && candidate == self.doc && !locks_changed`
   —— force=true 恒走 `roll_slots`（新 worker 从 pending_doc 装配，装配期重读磁盘 manifests →
   新模块代码生效）。
4. **复用不复制**：`locks_changed`/`lock_diff` 已 `pub(crate)`；`release_locks` 现为私有 `fn`
   ——提为 `pub(crate)` 后三件一并搬用，不复制实现。
5. **文档四件套**（CLAUDE.md 红线）：`CHANGELOG.md` + `docs/devkit/{api-manual,scenarios,SKILL,README}.md`——
   force 行为变更（YAML supervisor 空转 → 恒换代）、applied 含 `±name@ver`、错误/限制表加
   「半成品调用 → 500 回滚旧代」、SKILL 陷阱速查补半成品契约与 staged 连带提交。

6. **基线同步点**：Rollback 成功臂（`config_ops.rs:309-313` 同步段）同样刷新锁基线（与 doc/cfg
   一起），保持审计/断言流水干净；**崩溃补员的漂移接受并登记**——respawn 直接按盘上 manifests
   装配、可能把新模块带上线而基线仍旧，下一次非 force reload 重复报一次 `+name@ver` 并多滚一代，
   无害（自愈），文档写明。
7. **supervisor 形态 `GET _system/config` 无 `modules` 键**：与单进程侧的差异登记文档即可，
   本设计不补齐（补齐需动 ConfigOp::Get + worker 注入，超范围）。

## 评审后裁决（builder check 2026-12-19，全部已裁决，无需再问）

| # | 问题 | 裁决 |
|---|------|------|
| 1 | DSN 分支锁快照是否 fold CLI 挂载 | fold（与 boot/worker/YAML 分支对齐，见实现要点 2） |
| 2 | 坏 manifests 两种失败时序 | 预检 fail-fast 400 不 roll（(a) 解析失败）与换代后装配失败回滚 500（(b) 树不完整）分别登记；boot 基线失败 best-effort |
| 3 | dev(TS) supervisor 形态范围 | 不在锁 diff 范围（per-request mtime 失效已覆盖），文档登记差异 |
| 4 | URL 挂载 materialize 进 apply_patch 临界区 | 锁快照排除 URL 挂载，文档登记检测盲区 |
| 5 | `workers:N` 进 HTTP 响应？ | 不进——HTTP 形状零变更，workers 仅内部 body 与既有 GET 输出 |
| 6 | 回滚/补员基线漂移 | Rollback 成功臂刷新；崩溃补员漂移接受并登记 |
| 7 | supervisor GET 补 modules 键 | 不补，差异登记文档 |

## 留给 builder 的裁量

- 锁基线字段命名与更新时机的放置（Supervisor 字段、config_ops/rollout 归属）。
- 测试 fixture：锁 diff 纯函数单测 + supervisor 真进程 e2e（照 `oj/tests/supervisor_unix.rs` 骨架，
  YAML tmpdir 树，改 manifests 版本 → force reload → 断言 applied / 新 pid / 新代码探活）。
- Windows 腿跑法（CI 矩阵）；`cargo fmt --check` / `cargo clippy --release --workspace --all-targets
  -- -D warnings` 门禁。
- worker 侧 `trigger_sync(false)` 在 DSN display path 的行为顺手核查（不阻塞本设计）。

## 验收

1. YAML supervisor：装模块（改 manifests 版本 + 新文件）→ `POST ?force=1` → applied 含 `±name@ver`、
   generation 推进、worker pid 全新、新代码路由探活 200；全程连接不断（N+1 滚动）。
2. force 纯回收：doc 与锁均未变 + force=1 → 仍换代（新 pid），`applied=[]`。
3. 幂等回归：非 force 且全未变 → `unchanged=true`、不换代、pid 不变。
4. 失败两腿：(4a) manifests 解析失败 / 挂载目录缺失——`release_locks` 预检 fail-fast，400 拒绝、
   不 roll（与单进程 `do_reload` 同口径）；(4b) manifests 可解析但模块树不完整——roll 启动后
   新 worker 装配失败 → 3 次重试 → 回滚旧代、500、服务存活、旧代码继续服务。
5. 非 force 装模块 reload（DSN 与 YAML）：锁变 → 判 changed → 换代生效（不再误报 unchanged）。
