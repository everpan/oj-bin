# 设计：文档引擎全量内置 oj runtime（engine worker 退役，docs/18 框架侧）

> 状态：设计定稿待评审。上游需求 = oj-office `docs/18-upstream-inruntime-requirements.md`
> （2026-12-06 用户裁决：不保留 engine worker，全量内置，四期退役）。
> 本文档是 **oj-bin（框架侧）** 的实现设计；bundle 物化与消费侧换线属 oj-office 侧，不在本设计内，
> 仅在分期中标注依赖点。

## 1. 意图与 why

engine worker（oj-office `packages/engine-worker`，Node 进程 :9901）与 xlsx-sidecar-gateway
（第二个 Node sidecar，包装 vendored 原生二进制）退役，文档转换引擎全量内置进 oj runtime。

动机：部署形态收敛为「单 oj 二进制 + 插件」；convert 任务平面（convert_jobs 表 + TLA 消费）与执行体
统一在 oj 内；OOM/超时爆炸半径在 isolate 内收敛（现消费端 files/complete 的 base64 rope FatalOOM
会杀整个进程——oj-office docs/11:89 台账项）。

用户裁决（2026-12-06，本设计已固化）：
1. REQ-U2 做成**通用 worker isolate API**（不是 convert 专用的内部队列池）。
2. REQ-U3 走**定向 shim**（Buffer JS + node:crypto/zlib 缺口原语做 Rust op；不集成 deno_node 整包）。
3. REQ-U7 拍板 **(a) Rust 内嵌 CDP 客户端**（不引 chromiumoxide，复用 tokio-tungstenite 自写最小 CDP）。
4. xlsx-sidecar-gateway **内置**：vendored Rust 引擎（calamine + ironcalc）包装为 oj cdylib 插件。
5. jsdom **按需加载**（Worker 内首次 docs job 时 import 后驻留，不预装）。
6. Worker 池 `maxWorkers` 默认 **2**。
7. bundle 物化工具链在 **oj-office 侧新建**，体积/冷加载预算以 P0 探针实测为准（docs/18 的 3-8MB 无物证）。

## 2. 目标 / 非目标 / 反目标

**目标**
- 四期迁入全部转换面；P4 关账删除两个 Node 边车进程（engine-worker :9901、xlsx-sidecar-gateway 随机口）。
- 每期交付对应探针（REQ-U8），验收编号进 release notes。
- REQ-U6 收口：任务级看门狗预算，分钟级转换不被池级 5s 闸杀。

**非目标（明确不做）**
- 完整 HTML structured clone（Map/Set/Date 循环引用不承诺；JSON + ArrayBuffer 覆盖转换负载）。
- 完整 node builtin 面（只承诺探针钉住的 shim 清单；未实现 builtin 保持明确报错）。
- OCR 腿（pdf 扫描件保持 scanned-unsupported，oj-office pdf-convert.ts:21-25 现状）。
- WHATWG Worker 语义全集（不追 transferable/SharedArrayBuffer/MessagePort 全家）。
- 把 oj 变成通用 Node 兼容层。

**反目标**
- 框架核心（src/）出现文档域语义（xlsx/pdf 引擎必须住插件，见 §5.8）。
- 为单一消费体（convert）定制的私有通道——worker API 必须通用可用。

## 3. 约束（红线，摘自 CLAUDE.md + 摸底事实）

- `bootstrap.js` 必须保持 7-bit ASCII——Worker/shim 的 JS 胶水走内嵌模块表（`ascii_str_include`
  先例：test_bootstrap.js），不进 bootstrap。
- `JsRuntime` 是 `!Send`：每个 worker isolate = 独立 OS 线程 + own current_thread runtime（TaskPool
  同构，src/bridge/task_pool.rs:566）。
- 插件 `panic = "unwind"`（`oj_plugin_entry!` 依赖 catch_unwind）；ABI_VERSION 严格相等门禁；
  **加轴零破坏**（plugin_loader 逐轴 dlsym，缺符号 = 不提供该轴）。
- 用户可见变更随版本同步 CHANGELOG + devkit 四件套（api-manual/scenarios/SKILL/README）。
  Worker API、`oj probe runtime`、node:* shim 面都是用户可见面。
- 摸底事实（约束设计）：pdfium wasm 是**单实例全局堆状态，编辑不得交错**
  （oj-office apps/pdf/src/main/text-edit.ts:2212 注释）→ pdf 面必须归置专用 isolate 串行。
- jsdom 整包 6.6MB；pdfium.wasm 4.6MB；engine 面有跨包树相对引用（`../../../apps/pdf/...`）与
  `?raw` 片段导入——bundle 物化必须一并处理（oj-office 侧工程）。

## 4. 摸底对账（docs/18 errata，写回时替换 §2 三档表）

| # | docs/18 假设 | 代码事实 |
|---|---|---|
| 1 | 「17 面」 | 14 个 face 模块 / 38 条 POST 路由（server.ts:636-650 固定 13 + D3 条件 23 + inspect） |
| 2 | C 档 = pdf-read + pdf-convert | **pdf-ops（/pdf/op 25-op 注册表）整面缺席**；依赖 pdfium + harfbuzz-subset 双 wasm + pdf-lib + 系统字体文件 |
| 3 | lazy-media 在 D 档（playwright/媒体转码） | `/lazy/prepare` = node:crypto createHash + **node:zlib inflateRawSync** + 自写 zip 解析，零 Chrome → **A 档** |
| 4 | A 档含 sheet-open、parse-text「纯 JS」 | sheet-open 依赖 **xlsx-sidecar-gateway 进程**（Node 壳 packages/xlsx-sidecar-gateway + vendored **Rust** lib apps/sheets/native/xlsx-engine：calamine 0.37 + ironcalc 0.9 + cfb + zip）；parse-text 依赖 fs 临时文件 + pdfjs-dist + standard_fonts 磁盘资产 |
| 5 | REQ-U1「3-8MB bundle 预估」 | 仓内**不存在任何预打包产物**；生产形态是启动时 vite ssrLoadModule（index.ts:48-114）；体积预算以探针实测为准 |
| 6 | 「oj runtime 无 child_process」 | exec 面已存在（src/bridge/exec.rs：白名单 argv 模板 + pgid 击杀 + 超时）——不改变 U7 结论，但进程管理基建有参考实现 |

消费端 OOM 链路（REQ-U5 的真实依据）：files/complete 全量腿整包 blob.get 进 V8 + 逐字符拼 base64
rope（oj-office src/shared/bytes.ts:83-84）→ FatalOOM 杀整个进程；Stage 1/2（oj v0.1.47
blob.move/readRange）后 73MB pdf 写路径放大 2.3×→1.06×；余项 lazy-media +1.33×（docs/15:19，Stage 3）。

convert_jobs 蓝本已在旧栈运行（oj-office src/convert/schema.yaml：id/kind/user_id/args_blob_key/
status/result_blob_key/error/timestamps；认领 = 条件 UPDATE pending→running；sweep 10min stale
reclaim；TLA 消费者 convert_worker_task.ts 头注即 REQ-U6 蓝本依据）。ojm 侧未迁移，docs/17 为迁移提案。

## 5. 各 REQ 设计

### 5.1 REQ-U2 Worker isolate（枢纽）— `src/bridge/work_pool.rs` 新模块

**JS 面**（内嵌胶水模块，ASCII 约束见 §3）：

```js
const w = new Worker("./convert-worker", { heapLimitBytes, budgetMs });
const reply = await w.post(msg, { budgetMs? });   // 拉取式：resolve = worker 首条回报
const next = await w.recv();                      // 拉取后续缓冲回报（无则挂起，worker 死则 throw）
w.onerror = (e) => { ... };                       // 异步死亡通告（post/recv 在途者同时 reject/throw）
w.terminate();                                    // 显式回收
```

**消息/错误契约（冻结——评审 B/F1 定形状 + 评审 A/C1 定投递模型）**
- **投递一律拉取式（评审 A/C1，CRITICAL）**：主 isolate 是池化的——请求间隙归还池闲置，
  推送回调没有执行者；在无关请求中执行则串那个请求的 ReqState（跨租户串号腐蚀响应）。
  因此 **onmessage 推送通道不存在**：回报缓冲在 slab，只能在「当前已 checkout 的 isolate」
  内经 `await w.post()`（resolve 首条）与 `await w.recv()`（后续缓冲）消费。常驻推送只可能
  发生在 isolate 永久钉住的宿主（TaskSession/WsSession 先例，mod.rs:2085/2138）——本设计
  不开此口，消费方需要持续流就在自己的常驻循环里 `recv()`。
- 错误信封（kind 是唯一判别字段，文案可演进、kind 不可改名）：
  `{ error: true, kind: "handler"|"budget"|"oom"|"crashed"|"terminated"|"overweight"|"busy",
     message: string, data?: any }`。业务靠 kind 区分「可重试」（handler）与「须重建」
  （budget/oom/crashed/terminated）。`w.onerror` 收死亡类信封（oom/crashed/terminated）；
  在途 post/recv 以同一信封 reject/throw。
- `terminate(): void`；在途 post/recv 以 `kind:"terminated"` 落定；出向缓冲丢弃。
- 缺省：`heapLimitBytes` = `server.js_heap_limit_bytes` 同值；`budgetMs` = config
  `work.budgetMs`（默认 **30s**）。
- 并发：每 worker 处理深度 1 串行——上一条未落定再 `post` → 同步 throw `kind:"busy"`。
  批量排队由消费侧 convert_jobs 承担（与「显式失败好过排队」裁决一致；pdfium 单飞与 docs
  多 job 两种消费形态均以此为准）。

**spec 解析规则（冻结——评审 B/F2：oj build 只改写 import 语句 specifier，不改字符串字面量，
`"./x.ts"` 字面量在 release/dist 形态必断）**
- **Worker spec 不写扩展名**（`new Worker("./convert-worker")`）：loader 按 `.ts` → `.js`
  候选序列探测（复用 module_loader resolve_cjs_relative 同款序列）——dev 命中 .ts 走转译，
  release 命中 .js，双形态零改写。
- 解析锚点 = **调用方模块文件所在目录**（与 OjModuleLoader referrer、WHATWG base URL 一致）；
  worker 内相对/`#` 别名/裸导入沿用同 loader 规则。
- **worker 代码钉死构造时刻**（`?v=<mtime>` 快照）：dev 热重载不波及已存 worker，
  重建 = `new Worker`——写进 SKILL 陷阱速查（防「改了没生效」工单）。
- 跨线消息超过 worker heapLimit 的 50% → 主 isolate 侧 postMessage 直接 reject
  `kind:"overweight"`，不给 worker 侧分配机会（评审 B/F6：单巨型分配是 runtime.rs:47-52
  已知进程级边界，便宜且彻底的前置闸）。

**worker 侧形状（冻结——builder check #1：主侧契约已定，worker 侧对称定死）**
- worker 模块装载后，宿主在其全局挂 `onmessage`/`postMessage`（self 形态）：worker 代码
  `onmessage = (e) => { ...; postMessage(reply) }`。
- worker 的 postMessage 回报路由：**首条** resolve 主侧 pending `post()`，后续进 slab 缓冲
  （`recv()` 拉取；受 maxSlabBytes 预算约束，超限 worker 侧回报抛错）。
- 每隔离体串行邮箱：处理深度 1（builder check #1：pdfium 全局堆状态不得交错；旧 worker
  逐面单并发队列的内置等价物），与主侧 busy throw 同一语义的两端。

**worker 后端租户语义（builder check #4，安全姿态裁决——用户可否决）**
- Worker 的 db/kv/blob 等后端全局运行于**系统作用域**（与 task worker/cron 同级：非请求
  执行体的既有口径），**不继承创建者 handler 的租户上下文**。按用户隔离留在作业平面
  （convert_jobs.user_id 归属闸，args/result 走 blob key），与旧 engine worker 的
  「零鉴权零租户、隔离靠 localhost」语义对齐——迁移不引入新的隔离假设。
- devkit 登记：worker 内后端访问 = 系统作用域，勿在 worker 里做按租户的数据操作。

**release 构建态规则（builder check #8）**
- Worker spec 仅限**本地**（项目内路径；不接受 URL/远程 mounts 形态）。
- worker 内 import 边界 = project_root（与一切模块同规则；不越池根——oj-office convert
  manifest 的「池内 import 不得越池根」约定由其消费侧自行维持，框架不复制该约束）。
- dist 形态跨树引用（dist/<mod>-<ver>/ → bundles/）：同 project_root 内，loader 与
  `?v=` 版本化天然覆盖，无特殊处理。

| 环境 | `new Worker` | 请求态全局（finish/http.user/json.redirect） |
|---|---|---|
| serve handler / task worker | 可用 | worker 内恒 throw `no request context in worker` |
| oj exec / oj test / oj probe | 同 serve 可用（WorkerManager 进程级） | 同上 |

- 嵌套 `new Worker` 计入同一 `maxWorkers` 配额（进程级，天然封顶递归）。
- worker 代码可用全部非请求态全局（db/kv/blob/json/log/crypto…）；请求态全局为**抛错桩**，
  不做 undefined 静默。

**形态语义（已定，实现者不得更改）**
- 一个 Worker = 一个常驻 isolate：独立 OS 线程 + own current_thread runtime + own `JsRuntime`
  （全套 bootstrap 全局，`make: Fn() -> Bridge` 模式与 TaskPool 同构）+ own `OjModuleLoader`
  （spec 指向项目内 JS/TS 模块，转译/相对导入/裸导入全复用）。
- `maxWorkers` 进程级上限（config `work.maxWorkers`，默认 2）。**超上限 `new Worker` 直接抛错**
  （显式失败好过排队——排队语义已由 convert_jobs 承担；文案进 api-manual 错误表，见 §7）。
  **容量注记（builder check #7）**：常驻消费形态（pdfium 单飞 P2、jsdom docs P3、convert P1）
  各占一名额，默认 2 只够 P1；P2/P3 起 oj-office 部署需显式配置 `work.maxWorkers: 4` 级别
  （devkit 配置章给 sizing 指引；探针在显式配置下跑，勿在默认配置上假装能过）。
- 消息传递（诚实版结构化克隆）：JSON 走 serde_v8；`ArrayBuffer`/`Uint8Array` 走
  `Vec<u8>` → 跨线程通道 → worker 侧重建 `Uint8Array`。Map/Set/Date 循环引用不承诺，文档登记。
- **通道字节闸（评审 C1，CRITICAL）**：ArrayBuffer backing store 是 external memory，
  **不进 `heap_limits` 账本**——通道是 heap guard 的盲区，必须显式设闸：
  `work.maxMessageBytes`（默认 **128MiB**）在 Rust 通道入口量长度即拒（postMessage 抛错）；
  slab 加在途总字节预算 `work.maxSlabBytes`（默认 **256MiB**），超限拒收——防 fire-and-forget
  连发堆积（handler 不 await 时 promise 无人强制消费）。上限范式对齐 exec 10MB 闸
  （exec.rs:315）/ blob PUT 1GiB（serve/src/lib.rs:205）。此闸是 §1 动机成立的组成部分，
  不是可选项。
- **heapLimitBytes 默认与纪律对齐（评审 M2）**：`new Worker` 缺省 heapLimit =
  `server.js_heap_limit_bytes`（默认 256MiB）；**< 32MiB 装配 fail-fast**（复用主 isolate
  校验纪律，src/config.rs:739-746）。不做上限钳制（信任部署者意图），钳的是误配置。
- 跨线程 await：完成/回报通知 slab（`Arc<Mutex<Slab<...>>>`，受 maxSlabBytes 预算约束）+
  主 isolate 侧 async op（`src/bridge/ffi.rs` 的 FfiFuture 范式复用）。**唤醒 = 无 waker 纯轮询
  退避（500µs/2ms 级，ffi.rs:155-181 同款）**——不做跨线程 waker（waker 会在主 runtime 正执行
  JS 时触发，与池化主 isolate 语义不容；评审 A/C6）。**取消语义（FfiGuard 纪律，ffi.rs:215-225
  同款）**：awaiter 被 drop（请求超时/OOM 主 isolate 被杀）→ Drop 标记条目取消（只 mark 不
  take）；worker 事后写取消条目 = no-op 并释放缓冲——每个超时请求不留悬空条目拖 RSS。
- per-isolate 内存：`heap_create_params` + `install_heap_limit_callback`（runtime.rs:35-69 直用，
  v0.1.40 已验证）——`heapLimitBytes` 直传，fired → isolate 丢弃不回池 → onerror。
  **不做配置钳制**：worker 跑的是部署者自己的代码，信任级别与主 isolate 相同（recon：worker
  零鉴权零租户，租户语义在 oj 侧）。
- 超时回收：每 worker 单槽 KillSwitch（runtime.rs:300 同款，一 isolate 一槽天然成立）。
  `budgetMs` = Worker 级默认预算，单条 postMessage 可覆盖；处理完一条 disarm，空闲不武装。
  到点跨线程 `terminate_execution` → isolate 毒化丢弃 → onerror（错误可取，验收项）。
  **创建期同臂**：entry 模块 import（jsdom 6.6MB 级）用同一 KillSwitch 独立超时（评审 A/C4
  ——TLA 挂死的 entry 不得让创建永不返回、名额泄漏）。
- **SIGSEGV 兜底纪律（评审 A/C4，本项目有成文前科）**：一切 terminate/OOM/panic 丢弃路径，
  先跑**有界兜底 event loop 轮**（1s timeout 形态，runtime.rs:164-168 / mod.rs:976-982 先例）
  再 drop——未轮询完 event loop 的 isolate 析构会触发 V8 句柄错误（SIGSEGV 前科）。毒化
  isolate 永不重臂、永不回流任何池。
- **崩溃隔离（评审 A/C3 修正：不补员）**：线程 panic / isolate 毒化 → 标记死亡 + 向全部在途
  post/recv awaiter 派发错误信封 + **释放名额**。**不做 TaskPool 式补员**——补出的新 worker
  没有任何 JS 句柄指向（无主僵尸占坑），与「重建 = new Worker」自相矛盾；重建唯一入口是
  消费侧 `new Worker`。主 serve 进程不受影响（验收项：投递 10s CPU 死循环，主 loop 请求
  延迟不受影响）。
- **生命周期/回收（评审 A/C2，CRITICAL：回收不得依赖 JS 句柄寿命）**：JS Worker 句柄活在
  池化 isolate 堆里，创建 isolate 被丢弃（请求超时 KillSwitch / handler 异常 / discard）时
  句柄湮灭而管理器条目仍在——三条丢句柄路径都会漏名额，两次超时后 maxWorkers 耗尽、convert
  平面瘫痪。回收三件套：
  1. **discard 减员**：OOM/超时/panic 死亡即释放名额（上一条）；
  2. **idle TTL 清扫**：config `work.idleTtlSecs`（默认 300s），空闲超时 terminate；
  3. **换代清扫**：worker 携创建代际标，reload commit 时清扫先于本代创建的全部 worker
     （空闲即 terminate，忙的在消息边界 terminate；挂进 do_reload 交接序列——旧任务池排空后、
     commit 前，同享 abort-on-timeout 预算，serve_cmd.rs:544-599 先例；评审 A/C7）。
  超上限报错文案带当前存活数（运维识别泄漏）。
- **停靠原语（评审 A/C5）**：worker 线程空闲时必须停靠在**自身 current_thread runtime 集成的
  await 上**（tokio mpsc/Notify）或每轮检查 shutdown flag 的轮询——**禁止 std mpsc recv /
  condvar 无超时停靠**（terminate_execution 解不了非运行时停靠，join 永久挂死；reload 交接
  10s 有界拒绝后每次 reload 500）。停机次序 = 置位 → terminate → join（live 计数收敛形态同
  task_pool.rs:654-667）。
- WorkerManager 挂 **serve 进程级**（非 ReqState）：Worker 常驻跨请求；handler/task worker
  均可 `new Worker`。

**验收探针 `probe-worker`**：投递 10s 死循环主 loop 延迟不受影响；超预算任务回收且错误可取
（kind 断言）；1MiB heapLimit 投递大 JSON → OOM 回收且池可继续；1MiB 限额投递 10MB
**ArrayBuffer** → 断言主进程存活（触发 runtime.rs:47-52 已知边界则登记为限制，不许静默）；
overweight 消息主侧即拒（不触 worker）。全部腿裸跑（无 config/插件，见 §5.9 环境依赖列）。

### 5.2 REQ-U6 按任务看门狗（顺路收口，改动极小）

`TaskEntry` 增 budget 字段（声明面 = 任务模块导出可选常量 `export const budgetMs = 180000`，
task_connect 读模块命名空间取得——crontab.yaml 6-token 格式**不动**（7-token 现在即报错，
task_pool.rs:549），builder check #9）→ `worker_main` 的 `sess.fire("loop_body", budget)` 替代
池级 `self.timeout`（task_pool.rs:777）。
**预算作用域（评审 A/C10）**：只覆盖 loop_body 腿；teardown 保持池级 timeout 帽值（登记）；
cron/run-once 一次性作业预算另行声明（run_once 恒 30s，task_pool.rs:886——分钟级 cron 作业
本设计不解决，登记为已知边界）；`snapshot()` 快照元组带上 budget（perf F15 的轻量快照契约
随之扩一元）。
验收探针 `probe-budget`：注册 3 分钟预算的 long 任务不被 5s 闸杀；超预算回收且注册表落 Failed。

### 5.3 REQ-U1 自包含 ESM bundle（比上游假设小得多）

- loader 现状已支持 bare specifier + package.json exports（import/require 双条件）+ CJS 包装 +
  `?v=<mtime>` 版本化（module_loader.rs:430-504）——单文件无外部 import 的 ESM 从磁盘 import
  **今天就能跑**，无需框架改动。
- 框架侧只做约定：`<root>/bundles/*.js`（project root 内 → `ensure_within` 天然满足，handler 可
  直接相对 import）；`module_scan` 排除 bundles 目录（不被当业务模块/路由扫）。
- 体量上限与冷加载预算由 `probe-bundle` 实测（合成 3MB ESM 计时）；不设硬限。
- bundle 物化（vite build → 单文件 ESM，处理跨包树引用与 `?raw` 片段）= **oj-office 侧工程**。

### 5.4 REQ-U3 node-compat 定向 shim

- **Rust 新 op**（crypto.rs 邻位新模块 `node_compat.rs`）：
  `op_nc_sha1`、`op_nc_hmac`（md5/sha1/sha256 族）、`op_nc_pbkdf2`、`op_nc_aes_cbc`
  （encrypt/decrypt，key+iv）、`op_nc_rc4`、`op_nc_inflate_raw`/`op_nc_deflate_raw`。
- **已有复用**：md5（crypto.rs:231 字符串 + :242 字节）、sha256（:221/:286）、randomBytes（:306）。
- **依赖树已核**（Cargo.lock）：sha1 ✓ hmac ✓ pbkdf2 ✓ cbc ✓ aes ✓ flate2 ✓（zlib shim 零新依赖）；
  **rc4 不在树**（自写 ~30 行或 tiny crate，实现者选）。
- **JS shim 内嵌模块**：Buffer = vendor feross/buffer（MIT；仓内 vendor_sql_parser.js 先例；
  **自包含、不依赖 process 全局**——feross 生态普遍探测 process，此为 probe-nodecompat 验收项）；
  `createCipheriv/createDecipheriv/createHash/createHmac/pbkdf2Sync/randomBytes/
  inflateRawSync/deflateRawSync` 薄壳包 op。
- **loader 映射契约（评审 B/F3：两条既有报错契约都要兼容，插入点在 ensure_within/?v= 之前短路）**
  - 映射面按**精确 specifier**：`node:crypto` / `node:buffer` / `node:zlib`（预留 util/path 扩展位，
    不含子路径）。插入点：resolve_inner 的 scheme 检查处 `node:` 前缀短路 → 返回内嵌源（命名空间
    specifier `ojshim:node:crypto`，**无 `?v=`**——shim 随二进制不可变，mtime 版本化契约不适用；
    先例 `load_side_es_module_from_code`，mod.rs:943）；CJS require 路径在 is_node_builtin 判断处
    同款分流（module_loader.rs:68 ESM scheme 报错与 :756 CJS 报错是两条契约，后者文案已冻结进
    docs/devkit/api-manual.md:1052——承诺面 builtin 从该文案迁出进承诺表，其余内建保持原文）。
  - **裸名回落**：`require('buffer')` 仅在 resolve_bare **失败后**（node_modules 全程未命中）才
    回落 shim——保 Node 语义（node_modules 命中优先于内建），防 npm 同名包被静默遮蔽（行为漂移
    无报错是最难追的一类）。
  - **未承诺成员显式 throw**：shim 顶层对象为白名单，取未导出名即 throw
    `node:zlib.gzipSync is not in oj's shim surface (see probe-nodecompat)`——不做 undefined
    静默（静默传递会在几百行外炸出无关 TypeError）。
  - **承诺面 = 文档面**：逐模块导出名清单（本条上一行）即 api-manual 承诺表，「探针钉住的清单」
    指它，不是指探针跑过什么。
  - **承诺面发现时序（builder check #5）**：面代码 today 零直接 node:* import——真实 builtin
    需求在传递依赖（officecrypto/jsdom/vendored 引擎闭包），只有 oj-office bundle 物化后才能
    完整枚举（P1 交付物）。故 P0 shim 面 = 上表最小集；bundle 物化后 oj-office 侧做依赖扫描
    （vite build 的 external 报错清单即缺口清单），扩面走同一映射契约逐期进 api-manual。
    loader 的精确 specifier 映射表做成数据表（非 if 链），扩面 = 加表项。
- **验收探针 `probe-nodecompat`**：承诺面逐项绿；未承诺成员 throw 且文案命中；`node:crypto`
  与裸名回落两路径各一腿；Buffer shim 无 process 依赖一腿。裸跑。

### 5.5 REQ-U4 wasm（probe 先行）

- WebAssembly 是 V8 内建，deno_core 不拦——`probe-wasm` 验证 `new WebAssembly.Instance` 在 oj
  runtime 内完成真实装载（pdfium wasm 开件+光栅化为 oj-office 侧验收）。
- 线性内存上限：登记边界——heap guard 不覆盖 wasm backing store；如需钳制走进程级 v8 flag
  （`--wasm-max-mem-pages`，影响全进程，登记文档）。
- **pdfium 归置（约束 §3）**：pdf 面 job 打到专用 pdf isolate 串行（对齐现 worker 单例语义），
  避免 4.6MB wasm × N 实例内存账与全局堆状态交错。实现建议：oj-office 消费侧用一个常驻
  Worker（`probe-worker` 验证过常驻形态）承载 pdfium，pdf 面 job 单飞。

### 5.6 REQ-U5 字节通道（余量很小）

- 已存在：`blob.readRange(key, offset, len)` 短读截断（blob.rs:940-954，ABI 11 / v0.1.47）；
  流式上传 ABI 10（blob.rs:370，临时文件 append → finish rename 转正）。
- 框架侧余量：JS 侧 chunk-loop helper（内嵌模块，读侧 readRange 分块 + 写侧流式上传分块）+
  `probe-channel`（50MB 级进出全程 V8 峰值 < 2× 原始字节，无 base64 全量驻留）。
  **验收口径分层（评审 m7）**：< 2× 口径**只覆盖字节通道面**（lazy-media、files/complete）；
  DOM 面（jsdom 整包）任何 heapLimit 都装不下 50MB HTML 的 DOM 膨胀——DOM 面另立输入体积
  入闸（≤10MB 级，超闸**明确报错**而非 OOM），oj-office 侧消费时执行。
- 消费侧换线（files/complete、lazy Stage 3）= oj-office 侧。

### 5.7 REQ-U7(a) Rust CDP 客户端

- **自写最小 CDP 客户端**（`src/bridge/cdp.rs` 新模块，~600-800 行）：launch
  `--headless=new --remote-debugging-pipe`（见下）→ JSON-RPC id 匹配 → `Page.navigate` /
  `Runtime.evaluate` / `Page.printToPDF`。**不引 chromiumoxide**（拖整个 futures 族）。
- **泵线程归属（评审 A/C9）：专属泵线程 + 自持 current_thread runtime**（KillSwitch 看门狗
  先例）进程级持有 CDP 管道——泵绝不住任何 actor/主 isolate 的 runtime 上（宿主 panic 补员
  即死或 parked 不被驱动 → 全部 render 挂死）。并发 render 各自 `Target.createTarget`（独立
  tab，防 navigate 互踩打错页）+ 完成 `Target.closeTarget`；pending 表走 FfiGuard 式 Drop
  清理（请求被杀 → 清 pending 条目 + 关 target）。进程管理复用 exec.rs 全套（kill_on_drop
  exec.rs:634、kill(-pgid) kill_tree exec.rs:969、失败路径兜底 reap exec.rs:830）并显式 wait
  收尸；停机 = kill pgid + join 泵线程。
- **JS 面（builder check #6）：通用 `chrome.*` 全局**（launch 状态/navigate/evaluate/
  printToPDF 四原语）——浏览器自动化是通用框架能力（与 exec 同级），**文档域编排
  （html2docx 的量测流程）住 oj-office 消费侧**，反目标不破。原语为 async op，Worker
  isolate 与 handler 均可调；render 编排跑在常驻 Worker（同 pdfium 形态）。
- html2docx 量测不重写：oj-office extract.ts 的 11 个浏览器内提取 JS 片段原样经
  `Runtime.evaluate` 注入——换驱动通道，不换测量逻辑。printToPDF 参数（A4/margin/printBackground）
  CDP 原生直映；playwright 的 `networkidle` 等待语义需手写（启发式轮询即可，登记实现者决定）。
- **Chrome 生命周期**：config `chrome:` 段（`path?`（缺省走系统候选查找，与现 worker 同口径：
  CHROME_PATH → macOS/Win/Linux 标准路径）、`args?`、`maxInstances?`）；进程 spawn + pgid 击杀
  复用 exec.rs 范式（框架内部，不经 JS exec 面）；断线重拉（现 worker index.ts:257-261 同语义）。
- **CDP 形态语义（评审 M3/M4）**：
  - **通道优先 `--remote-debugging-pipe`**（fd 3/4 管道，DevTools 消息帧与 WS 同形，手写客户端
    反而更简）：无端口零本地暴露；父进程退出/崩溃 → 管道 EOF → Chrome 自杀，孤儿问题半自动消解
    （M4）。tungstenite 相应降为可选（pipe 为主路径）。`chrome:` config 保留 `portMode?` 逃生口。
  - **sandbox 默认保留**：`--no-sandbox` 不进默认参数；容器等确需场景经 config `chrome.args`
    显式声明 + 文档登记风险（渲染内容是用户上传的不可信 HTML，no-sandbox 下 renderer 漏洞 = 宿主级）。
  - **脚本执行策略与现 worker 行为对齐**（双跑基线不变）：/export/pdf 已 `javaScriptEnabled:false`
    （recon 事实）；/export/docx 保持页面脚本启用（networkidle 语义依赖），不可信脚本执行现状
    在 devkit 登记为已知边界。
  - **消息体积闸**：CDP 消息 / evaluate 返回 / printToPDF 输出设上限（对齐 exec 10MB 范式；
    printToPDF 单独宽额度，默认 256MiB）——50MB DOM 的 evaluate 返回与 100MB PDF 的 base64
    穿管道全程无闸就是进程级 OOM 的第四个岸。
  - **生命周期**：`maxInstances` 默认 **1**；重拉带退避 + 最大尝试次数，超限熔断报错；serve
    shutdown 全量 kill + join（TaskPool `shutdown_and_join` 同款）；profile 用 serve 生命周期
    单一目录（非 per-job），启动 sweep 上次残留；临时 html = mkdtemp 0700 + job 结束即删。
- D 档余量：仅 /export/docx 与 /export/pdf 两路由（lazy-media 已除名至 A 档，见 §4）。
- 过渡期最小渲染助手进程保留至本期关账（docs/18 §1 既有裁决）。
- **验收探针 `probe-cdp`**：探测系统 Chrome、launch、navigate、evaluate、printToPDF 产出非空 PDF。

### 5.8 sheet 面（xlsx-sidecar-gateway 内置，新增项——docs/18 未登记）

- 裁决 #4：gateway 的本体是 vendored **Rust lib**（calamine + ironcalc + cfb + zip，
  oj-office `apps/sheets/native/xlsx-engine`，Apache-2.0，lib/main 双形态）→ 内置形态 =
  **oj cdylib 插件**（如 `oj-xlsx-sheet`），包装该 lib 暴露 open/inspect/apply/unstage/gc 语义；
  Node 壳（packages/xlsx-sidecar-gateway）与独立 sidecar 二进制同批退役。
- 落位：插件 crate 住 **oj-office**（引擎是文档域语义，反目标禁止进 src/）；经 oj-plugin-ffi
  契约构建（git dep 或 vendored 拷贝——ABI 严格相等门禁使拷贝漂移立即暴露，实现者选）。
- **跨仓构建链（builder check #3）**：oj-bin 的 xtask/CI（plugin-matrix、plugins.lock、12-name
  插件清单）**全部只管 oj-bin workspace 第一方插件，不动**——sheet 插件的构建/发布归 oj-office
  自建（cargo build -p oj-xlsx-sheet --release + 产物入部署机的 `plugins_dir` /
  `OJ_PLUGINS_DIR` 发现路径，五级发现顺序已覆盖外部插件）。框架侧 P1.5 交付的只有：TYPED_AXES
  加名 + oj-plugin-ffi 的 `SheetVtable` 类型 + 宿主装配槽。
- **vtable 冻结前置条件（评审 M5）**：输入字节上限 + handle/流式语义是 sheet vtable 提案的
  **必答项与冻结前置**——cdylib 在 serve 进程内跑，内存不进任何 isolate guard；1GiB xlsx 走
  字节内嵌形态 = Rust 侧多份拷贝无上限（进程 OOM 第三岸）。对齐 blob.readRange 短读 +
  exec 10MB 闸范式。
- **契约（评审 B/F5：必须是新 typed vtable，不走 generic JSON 通道——GenericVtable 是
  JSON string 进出，xlsx 二进制载荷只能 base64 嵌 JSON，恰是 REQ-U5 立项要消灭的 1.33×
  放大反模式；「generic_axis.rs 为起点」的措辞废弃）**：
  - 新 typed 轴 `sheet`（`SheetVtable`）：签名二进制安全——`RVec<u8>` 进出或 handle 化
    （大载荷经 blob key + handle，≤ 阈值内嵌，阈值随 vtable 提案冻结）；async（FfiFuture，
    与全部既有轴同形）；错误经 RResult → JsErrorBox。
  - vtable 带 **caps/版本能力协商字**：oj-office 后续加 open/inspect/apply 之外语义不触发
    ABI bump——typed 新轴一次定对（GenericVtable 无此字段）。
  - 加轴四处同步（防 provides() 注释点名的「加轴漏改」回归）：`plugin_loader::TYPED_AXES` /
    `fill_typed_slot` / `Registrations::provides` / oj-plugin-ffi 新 vtable 类型。
  - 加轴零破坏注脚：旧插件 fallback 逐轴 dlsym 只遍历 TYPED_AXES，缺
    `oj_plugin_axis_sheet` 符号即跳过，真零破坏；但 `sheet` 自 P1.5 起为保留名——generic
    声明名为 sheet → 装配期 fail-fast（先例：predict.axis 与 mgmt.axes 冲突检查，
    serve_cmd.rs:1900；oj-plugin-ffi lib.rs:152-155 的保留名警示正是本例）。
  - 缺插件行为：`sheet.*` 为**抛错桩**，文案
    `sheet axis not provided (plugin oj-xlsx-sheet missing or not enabled)` 进 api-manual
    错误表；PluginInfo / `GET {base}/plugins` 透出 sheet 能力行。
- staging 链路不变（/v1/api/convert/staging 铸键 → PUT blob 直传 → sheet 面 path 语义改 key 语义，
  oj-office 侧改造）。

### 5.9 REQ-U8 探针交付（P0 先行）

`oj probe runtime` 子命令（oj/src/probe_cmd.rs + 内嵌探针模块，UPSTREAM-REQS v0.1.142-145 同节奏）：

| 探针 | 验收 REQ | 内容 |
|---|---|---|
| probe-bundle | U1 | 合成 3MB 单文件 ESM import 成功 + 冷加载计时 |
| probe-worker | U2 | 10s 死循环主 loop 不受影响；超预算回收错误可取；OOM 回收 |
| probe-nodecompat | U3 | shim 承诺面逐项绿 + 未承诺面报错清单 |
| probe-wasm | U4 | isolate 内 wasm 装载 + 实例化 |
| probe-channel | U5 | 50MB 级分块进出，峰值 < 2× |
| probe-budget | U6 | 长预算任务不被池级闸杀；超预算落 Failed |
| probe-cdp | U7 | Chrome 探测 → launch → navigate → evaluate → printToPDF |

输出：逐项 pass/fail/量测值（探针结果可进 release notes）。

**CI 契约（评审 B/F4：REQ-U8 的存在意义就是 CI/发布门禁，退码含糊则验收退化为人看 stdout）**
- 形态：`oj probe runtime [probe-name...] [--format human|json] [--allow-missing <probe>...]`
- 退出码：0 = 全部 pass；1 = 任一 fail；3 = 任一 skip 且未被 `--allow-missing` 豁免
  （clap 参数错误占 2，错开）。
- json（stdout 一行，先例 `oj exec --format json`）：
  `{"results":[{"probe":"worker","verdict":"pass|fail|skip","metrics":{...},"detail":"str"}],
  "summary":{"pass":n,"fail":n,"skip":n}}`——`probe`/`verdict`/`metrics`/`detail` 键名冻结；
  metrics 内键随探针演进（消费者只按 verdict 分流）。
- **环境依赖列**（CI provision 依据）：probe-bundle / probe-worker / probe-nodecompat /
  probe-wasm / probe-budget = **裸跑**（无 config、无插件、无后端，写进验收）；
  probe-channel = 需 blob 后端（缺 → skip）；probe-cdp = 需系统 Chrome（缺 → skip，勿假绿——
  env-gated 腿诚实登记先例）。

## 6. 分期（修订版）

| 期 | 内容 | 前置 | 退役面 |
|---|---|---|---|
| **P0** | probe 框架 + probe-worker/probe-budget/probe-bundle；work_pool 骨架 + Worker API；TaskEntry budget；bundles/ 约定 + scan 排除 | — | （基建，无面退役） |
| **P1** | node_compat shim + loader 映射 + probe-nodecompat；oj-office 侧 bundle 物化；迁移：pptx 全家、xlsx-write/check、crypto(officecrypto)、parse-text（data 口改造）、legacy 5 面、lazy-media（errata #3 提前） | U1 U2 U3 | ≈11 面 |
| **P1.5** | sheet 轴 + oj-xlsx-sheet 插件 + `sheet.*` 全局；sheet-open/inspect/unstage/gc 迁入；gateway Node 壳退役 | P0 | sheet 4 面 + 第二边车 |
| **P2** | probe-wasm/probe-channel 收口；pdf-ops + pdf-read + pdf-convert 迁入（pdfium 常驻 Worker 单飞） | U4 U5 | +3 面 |
| **P3** | docs 8 面迁入（jsdom 按需加载：docs 专用 Worker 首个 job import 后驻留；heapLimitBytes 按需拉高） | U2 内存语义 | +8 面 |
| **P4** | cdp.rs + chrome manager + probe-cdp；render 2 路由迁入；**删 packages/engine-worker 与 :9901 全部部署面** | U7 | 全部退役，关账 |

每期迁移配 diff 探针双跑对拍（docs/18 §6.3：同一输入两条链路同输出，防行为漂移）——双跑 harness
在 oj-office 侧，框架侧只需保证 Worker API 足以承载同形调用。

## 7. 留给实现者的决定

- `work` 配置段与 JS 全局的最终命名（本设计用 `work.maxWorkers` / `new Worker`，可微调）。
- 探针 human 输出的排版与 `--format` 细节（退出码/schema 键已冻结，见 §5.9）。
- rc4 实现方式（自写 vs crate）。
- CDP `networkidle` 等待的启发式实现。
- probe 模块的内嵌方式（ascii_str_include 先例）。
- `work.warmup?`：serve 启动预热指定 Worker（评审 m8——Worker 冷启动 + 首个 docs job 的
  jsdom import 叠加 1-2s 级首请求延迟；convert_jobs 本异步，不预热也正确，故留实现者）。
- RSS 级进程护栏（评审 M2c/m6）：P2 pdfium 落地时新增 sampler 线程（`/proc/self/statm` 或
  mach task_info），超进程预算 → KillSwitch 范式 terminate 全部 worker——heap guard 管不到
  wasm 线性内存与 V8 external，这是 cgroup 之外唯一进程内手段。P0 不阻塞。

### 7.1 devkit 逐期交付清单（评审 B/F8：报错文案是用户可见契约，实现者不得随手发明）

| 期 | api-manual | SKILL 陷阱速查 | scenarios |
|---|---|---|---|
| P0 | `new Worker` 新章（构造参数表 + §5.1 消息/错误契约 + 限制表行：克隆受限/无 transferable/maxWorkers 超限文案/overweight 文案/代码钉死构造时刻）；`oj probe` 命令 + 退码表；config `work:` 段 | ①postMessage 双通道（Promise+onmessage）怎么用 ②worker 代码热重载不生效→重建 ③spec 别写扩展名（F2 方案 A）④并发 postMessage → busy throw ⑤overweight 边界 | convert-job worker 模式一篇 + probe CI 接入配方一篇 |
| P1 | node:* shim 逐模块导出名承诺表；api-manual.md:1052 现行文案行更新（crypto/buffer/zlib 迁出「not available」，其余内建保持原文）；未承诺成员 throw 文案进错误表 | ⑥裸 `require('buffer')` vs `node:buffer` 何时拿到 shim（node_modules 优先） ⑦未承诺成员 throw 指路 probe | — |
| P1.5 | `sheet.*` 节（插件在位/缺位抛错桩两形态） | ⑧sheet 为保留名，generic 声明 fail-fast | — |
| P4 | `chrome:` config 段 + CDP 面边界（no-sandbox 风险登记） | ⑨Chrome 候选查找与 CHROME_PATH | — |

文案框架（信封形状、kind 判别、前缀结构）本设计已冻结；逐条文案与实现同期定稿、当期进
api-manual 错误表（xtask devkit 契约用例校验产物一致）。

## 8. 风险

1. **U2 是枢纽**（docs/18 §6.1 同判）：Worker 语义（跨线程 await slab、预算回收、崩溃隔离）若不达
   验收，全内置退化为同 loop 内置（阻塞回归）。缓解：P0 probe-worker 先行，失败早暴露。
2. **进程级 OOM 的多岸防线**（评审 C1/M5/m6 汇总）：heap guard 只管 JS 堆；通道字节闸
   （§5.1 maxMessageBytes/maxSlabBytes）、sheet vtable 资源前置（§5.8）、CDP 消息闸（§5.7）、
   RSS 护栏（§7，P2）是四道独立岸防——任何一道缺失，「isolate 内收敛」即漏回进程级
   （files/complete FatalOOM 换岸重演）。
2. **bundle 物化工程风险**（oj-office 侧）：跨包树引用、`?raw` 片段、wasm 资产路径、
   vendor 闭包（禁 npm install）——体积与冷加载预算以 probe-bundle 实测，无物证不冻结承诺。
3. **jsdom × N isolate 内存账**：按需加载（裁决 #5）后只有 docs 面 Worker 付账；并行度受
   maxWorkers=2 天然封顶。
4. **CDP 无 playwright 便利层**：等待语义（networkidle）、目标/target 管理需手写；render 精度
   依赖真 Chrome，测试需 CI 有 Chrome（无则 probe-cdp skip 登记，勿假绿）。
5. **双跑一致性**：P1-P3 并存期 diff 探针防行为漂移（docs/18 §6.3）。
6. **FFI 契约演进**：sheet 新轴加 vtable 不 bump ABI（加轴零破坏）；但 sheet vtable 一经发布即
   冻结，先提案后实现。
