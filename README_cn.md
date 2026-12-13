# JavaScript Is All You Need

> `only-js`（代号 **oj**）—— 把 JS/TS 运行时（`deno_core` / V8）嵌入 Rust 的低代码后端框架。
> 按目录写 `api.ts`，目录树即路由表；改文件即生效，编译产物可发布。

[English](README.md) | 简体中文

---

## 初衷

toB 项目的实施过程中，往往需要 `低代码` 来快速交付。市场上低代码的实现五花八门、奇花异放，
但剥开外壳，本质都是一个高度可配置的系统——而在所有配置形态里，**能编程的配置是最高级的**。
以往的做法通常是在后端语言里嵌入脚本（lua、js），其中 js 因开发者基数庞大而热度最高。

问题是：无论选哪门后端语言，复杂性都躲不掉。你既要养一门 java / golang / c# 的后端技术栈，
又要解决「如何在这门语言里嵌入并驾驭 js 运行时」；同时前后端分离开发本身，还带来了沟通成本与
知识传承的组织问题。

本项目打算集大成，**将前后端统一到 JS/TS 一门语言上**。

### 那 Node.js 已经够用了，为什么还要再搞一个？

因为「能跑 JS」从来不是这里的难点，**「让业务只写 JS，其余全部由宿主兜住」才是**。
本项目的取舍与 Node 明显不同：

- **交付形态**：核心是一个 Rust 二进制。运行期不需要 `node_modules`、不需要装工具链；
  业务模块可构建成带版本的产物目录 + 确定性 `.tgz` 发布。
- **安全护栏下沉到 Rust**：SQL 的动态标识符（表名/列名）只能来自 Rust 侧
  `SchemaRegistry` 白名单，值只能走绑定参数——业务写错也拼不出注入。多租户、JWT 鉴权、
  OIDC（内置 OP + RP）、证书校验、静态目录穿越防护都在宿主里，不靠业务自觉。
- **零配置路由**：目录镜像即路由，不写一行注册代码（见下文）。
- **能力可装卸**：数据库方言、S3、Redis、ES、Kafka/RabbitMQ、SMTP、LDAP 都是 **cdylib 插件**，
  按需装载；不装的能力不进二进制、也不引入依赖。
- **可控的执行环境**：`JsRuntime` 池化复用 + 超时看门狗（`KillSwitch`），
  单请求跑飞不会拖垮进程；失败的 runtime 直接丢弃而非复用。
- **dev / release 双模**：dev 直接跑 `.ts`（按需转译 + 热重载），release 跑预构建 `.js`
  （不转译、按锁聚合）。同一份源码，两种模式按目录内容自动判定。

---

## 快速开始

```bash
cargo xtask build            # 构建并归置 bin/oj + bin/plugins/<triple>/（release；首次拉取预编译 V8）

# dev：直接跑 .ts 源码（目录内无 manifests.yaml → 自动判定 dev/ts，改文件即生效）
./bin/oj serve -c sample/config.yaml --api-path sample/src

# release：先构建产物，再跑 dist/（目录内有 manifests.yaml → 自动判定 release/js）
./bin/oj build  -d sample/src -o sample/dist
./bin/oj serve -c sample/config.yaml --api-path sample/dist
```

> 统一使用编译产物 **`bin/oj`** 运行示例与业务：它由 `cargo xtask build` 一次性产出
> （含全部第一方插件 cdylib），运行期不依赖 cargo / Rust 工具链，同一产物在相同平台
> 的不同环境间直接拷贝可用——比 `cargo run` 更可移植、行为更一致。命令路径参数相对
> **当前工作目录**（CWD）；以下文档示例均默认在仓库根执行。

启动时把模块清单与路由表写入日志（**终端默认静默**，只落盘；加 `--console-log`
或配 `server.console_log: true` 可让终端也输出）：

```bash
tail -f sample/logs/server-*.log
```

```bash
curl 'http://localhost:9778/v1/api/user/account/?id=1'
# → {"code":0,"msg":"ok","data":[{"id":1,"name":"neo","role":"admin"}]}

curl http://localhost:9778/v1/api/plugins   # 已装配插件自描述（公共端点）
```

> 网络受限时设 `V8_FROM_SOURCE=0` 强制走预编译包——**不要**从源码编译 V8。

### 关于 `bin/oj`：统一的编译产物入口

`cargo xtask build` 一次性产出 `bin/oj`（主程序）与 `bin/plugins/<host-triple>/`
（全部第一方插件 cdylib）。**所有示例与业务运行统一走 `bin/oj`**：

| 命令 | 作用 |
|---|---|
| `./bin/oj serve -c <config> --api-path <src\|dist>` | 启动服务（目录无/有 `manifests.yaml` 自动判定 dev/ts、release/js） |
| `./bin/oj build -d <src> -o <dist>` | 构建模块：转译 TS → `dist/<module>-<version>/` + routes.js + manifests.yaml + .tgz |
| `./bin/oj test -c <config>` | 进程内跑 `*.test.ts` 用例（无需起服务） |
| `./bin/oj exec [-e code \| file \| --repl]` | 直接执行脚本（完整后端注入；纯计算脚本**无需 config**） |
| `./bin/oj migrate / test fixture / schema diff` | 迁移 / 演示数据 / schema 对账 |
| `./bin/oj openapi --check` | 由路由表生成 OpenAPI 3.1 / CI 漂移门禁 |
| `./bin/oj secret keygen / seal / open` | 配置凭据密封（config 里的 `ENC[...]`） |
| `./bin/oj info` | phpinfo 风格诊断（版本/ABI/插件/后端注册，值不出） |

- **可移植**：`bin/oj` + `bin/plugins/<triple>/` 即自包含发行单元——目标机无需
  Rust / cargo / Node 工具链，整体拷贝即可运行（或直接用 `scripts/deploy.sh`
  产出发行包）；`cargo build --workspace` 供开发期构建，产物同样归置到 `bin/`。
- **一致**：文档示例、CI、生产共用同一入口，不随 cargo 调用方式与特性解析变化。
- **路径语义**：CLI 的 `--api-path` / `--app-path` 相对**当前工作目录**（CWD）；
  config `mounts:` 内的 api/web 目录相对 config 文件所在目录。
- **准入门（v0.1.58）**：顶层 `mounts:`（config + CLI 折叠后）为空则拒绝启动。
  `test` / `migrate` / `exec` / `openapi` 等命令可用 `--site <prefix>` 选定某个
  api 挂载（只用该树与其前缀）。

---

## 一个 handler 长什么样

`api.ts` 默认导出方法表（`get`/`post`/`put`/`del`/`patch`/`head`/`options`）。
全局对象由宿主注入，无需 import；`json.ok` / `json.fail` 之一必须被调用一次以结束会话。

```ts
function get(): void {
  const id = Number(http.param("id", 0));
  db.table("account").select(["id", "name", "role"]).where({ field: "id", op: "eq", value: id })
    .all()
    .then((r) => (r.length ? json.ok(r[0]) : json.fail(404, "no such account")))
    .catch((e) => json.fail(500, String(e)));
}

function post(): void {
  const b = http.body as { name?: string };
  if (!b.name) { json.fail(400, "name required"); return; }
  db.exec("insert into account (name) values (?)", [b.name])
    .then(() => json.ok({ created: true }))
    .catch((e) => json.fail(500, String(e)));
}

export default { get, post };
```

响应统一为 `{code, msg, data}` 信封。注入的全局对象：

| 全局 | 用途 |
|---|---|
| `json` | `ok` / `fail` / `header` / `redirect` / `stream` / `sse`——统一信封、响应头、3xx 与流式响应 |
| `http` | 只读请求上下文：`method` / `param()` / `query` / `headers` / `body` / `files` / `tenantId` / `user` |
| `db` / `DB(name)` | SQL 访问；`db === DB("default")`，多库按名取用；`db.asSystem` / `db.asTenant` 请求级身份 |
| `kv` / `redis` | 键值存储（未配 Redis 时为内存实现） |
| `blob(name)` | 对象存储（local / s3；大文件直传 `blob.uploadUrl`） |
| `bus` | 发布订阅（`publish` / `subscribe`），跨实例广播 |
| `es` | Elasticsearch（`search` / `index` / `del`） |
| `mail` | SMTP 投递（`send` / `enqueue`，白名单校验在宿主） |
| `Kafka(name)` / `RabbitMQ(name)` | 命名 MQ 客户端（长任务上下文） |
| `tasks` | 长任务（`src/tasks/` 池化任务 + crontab） |
| `ws` | WebSocket 帧上下文（`join` / `broadcast` 房间原语） |
| `cert` / `jwt` / `bcrypt` / `crypto` | 证书/JWT 签验/口令哈希/AES-GCM 等原语 |
| `oidc` / `ldap` / `ldap(name)` | OIDC 原语与 LDAP 目录 |
| `fs` | 本地文件（jail 到 `fs.root`） |
| `vars` | 部署期常量（config `vars:` 段，fail-closed） |
| `plugins()` | 已装载插件自省 |
| `ojInfo()` | 运行时诊断（与 `oj info` 同源） |
| `finish()` | 结束会话但不写响应 |

---

## 目录镜像路由

目录树 **就是** 路由表，无需注册：

```
sample/src/
  user/
    manifest.yaml            # name / desc / version（构建产物版本来源）
    account/api.ts           → /v1/api/user/account/
    profile/detail/api.ts    → /v1/api/user/profile/detail/
    item/api.ts              → /v1/api/user/item/{id}   （见下）
    _shared/validate.ts      # 下划线前缀 = 私有，不成路由
  news/
    api.ts                   → /v1/api/news
    ws.ts                    → /v1/api/news/ws          （WebSocket）
```

- **路径参数**：给 handler 挂 `.route` 即可替换目录镜像——
  `detail.route = "{id}"` 使 `/v1/api/user/item/{id}` 可达（此时 `/v1/api/user/item` 为 404）。
- **导入别名**：共享代码不必再数 `../` —— `#_shared/validate` 锚在**本模块根**
  （`user/_shared/validate.ts`），`#/user/_shared/validate` 锚在 **src 根**。锚点由引用文件
  自身位置派生，故同一写法在 dev 与 release 都成立；`oj build` 会把它实化为带版本段的相对
  路径（跨模块别名须在 `manifest.yaml` 声明 `deps`）。
- **WebSocket**：`ws.ts` 每收到一个文本帧执行一次。首帧 `bus.subscribe("news")` 订阅主题后，
  任意 handler（含其它实例）的 `bus.publish("news", ...)` 都会广播到该连接。
- **前缀（v0.1.58）**：`/v1/api` 来自 api 挂载的 `prefix`——挂载自带完整 URL 前缀，
  写什么 URL 就是什么；多套 API 目录/多静态站点各写一条挂载即可（最长前缀命中，
  跨挂载不回落）。

---

## 配置概览（`config.yaml`）

块存在即启用、缺省即关闭——这是配置的总原则（完整说明与**旧键迁移对照**见
`docs/user-manual.md` §3/§3.1）。

```yaml
# 挂载表（v0.1.58）：一行 = 一个 URL 前缀 + 一个目录（api/web 恰好其一）。
# 旧 server.api_prefix / app_path / app_prefix / static_sites 已删除。
mounts:
  - prefix: "/v1/api"    # api 挂载：/v1/api/<module>/...
    api: "src"           #   dev 跑 src、release 跑 dist，逐条目自动判定
  - prefix: "/"          # web 挂载：静态站点（仅 GET/HEAD，其余方法 405）
    web: "dist"
    # spa: true          # SPA 深链回落（默认 false，显式开启）
server:
  host: "localhost"
  port: 9778
  timeout: "30s"        # 单请求执行超时（熔断 → 408）
  pool_size: 4          # JS 执行并发度
db:
  default: "sqlite://db.sqlite"     # 多库混用：按名 DB("name") 取用
redis:  {}    # 配置存在即真连（启动 fail-fast）；注释掉 → 内存 KV
es:     {}    # 存在即启用 es.*
blob:         # 存在即启用 blob.* + {挂载prefix}/blob/{key} 下载路由
  driver: "local"       # local | s3
  root: "uploads"
tenant:       # 多租户：请求须带 header_key，值注入 http.tenantId
  enable: true
  header_key: "X-TENANT-ID"
auth:         # JWT：oj-auth 插件守卫（Bearer/cookie）+ auth 业务路由（sample/src/auth/）
  jwt_secret: "change-me"
  anonymous_paths: ["/health"]
```

---

## 架构概览

```
only-js/
  src/                 核心库：src/bridge/（JS↔Rust 桥、各后端轴）+ src/config.rs
  oj/                  CLI 二进制：serve / build / test / exec / migrate / schema / secret
                       / openapi / info 子命令（编排入口）
  serve/               axum HTTP 服务：挂载分发 → 执行 handler → 写回 Capture
  oj-plugin-ffi/       宿主与插件共享的 C-ABI 契约（ABI_VERSION 严格相等门禁）
  plugins/             cdylib 插件：oj-es / oj-db-{mysql,postgres} / oj-blob-s3
                       / oj-bus-{kafka,rabbitmq} / oj-kv-redis / oj-auth
                       / oj-mail / oj-ldap
  tools/xtask/         插件构建 / 拷贝 / 预检工具（产物归置到 bin/）
  bin/                 编译产物：bin/oj（主程序）+ bin/plugins/<triple>/（插件 cdylib）
  sample/              可跑的示例项目（config.yaml + src/ + dist/）
  docs/                设计与手册
```

**请求链路**：HTTP 请求 → `serve` 按前缀最长命中选挂载（api 挂载：内建
`/health`、`/plugins`、`/blob/{key}` → 路由表 → 前置管线（鉴权 + 租户）→ dev 目录镜像
兜底；web 挂载：静态服务）→ 从 `RuntimePool` 取出一个 `JsRuntime`、重置 per-request
状态 → 执行 `api.ts` 的对应方法（dev 模式先转译）→ 捕获 `{code,msg,data}` 信封 →
写回响应。

**JS↔Rust 边界**：`src/bridge/mod.rs` 用 `deno_core::extension!` 注册所有 `op_*`，
`bootstrap.js` 把这些 op 装配成上表的全局对象。每个后端轴（db / kv / blob / bus / es /
fetch / http / ws / mail / ldap）各自一个模块。

**插件**：启动时 `dlopen` 加载 cdylib，校验 ABI 版本与身份后，把插件 vtable 包装为核心后端；
插件内 panic 由 `oj_plugin_entry!` 的 `catch_unwind` 收敛为错误，不会 abort 宿主。
业务端点（如登录/登出）就是普通业务路由（见 `sample/src/auth/`），由 oj-auth 插件的
Bearer/cookie 守卫保护。

---

## 开发常用命令

```bash
cargo build --workspace                  # 构建全部成员（release，产物归置到 bin/）
cargo test --release                    # 根 crate 单元测试（release）
cargo test --release --workspace         # 全量测试（含 oj e2e，release）
cargo fmt --check                        # 格式门禁
cargo clippy --release --all-targets -- -D warnings   # lint 门禁（release）
cargo bench                              # criterion 基准

./bin/oj test -c sample/config.yaml             # 进程内跑 *.test.ts（无需起服务）
cargo xtask bin                                 # 构建 oj 并拷入 bin/oj
cargo xtask plugin <name>                       # 构建插件并拷入 bin/plugins/<triple>/
cargo xtask plugin <name> --check               # 插件预检（ABI / 身份 / semver / 符号）
cargo xtask build                               # 构建 oj + 全部插件到 bin/
cargo xtask smoke --bin bin/oj                  # 发布门禁（隐藏构建机源后跑最小 oj build）
```

异步测试请用 `tokio::test(flavor = "current_thread")`——`JsRuntime` 是 `!Send` 的。
不要用 `deno test`：handler 依赖的全局对象只存在于本 bridge 中。

---

## 设计红线

- **SQL**：动态标识符只来自 `SchemaRegistry` 白名单，值只走绑定参数，绝不拼接。
- **`JsRuntime` 是 `!Send`**：池及其持有者同处 `current_thread` 运行时；inspector/WS 用 `spawn_local`。
- **`panic = "unwind"`**：所有插件 profile 必须保持，否则跨边界 panic 收敛失效。
- **`bootstrap.js` 必须是 7-bit ASCII**（非 ASCII 会触发 deno_core 报错）。
- **配置凭据**：config 里的密码/密钥一律 `ENC[...]` 密封（`oj secret seal`）；
  私钥只放部署机，绝不进仓库。
- 失败的 runtime 一律丢弃，不回池。

---

## 文档

| 文档 | 内容 |
|---|---|
| `docs/user-manual.md` | `oj` CLI 与 `config.yaml` 完整参考（§3.1 旧站点键迁移对照） |
| `docs/dev-guide.md` | 开发手册（含加新 op 的步骤） |
| `docs/devkit/api-manual.md` | 业务开发手册（全局对象 API、场景、发布随包 devkit/） |
| `docs/bridge.md` | JS 全局对象与模块对照 |
| `docs/devkit/plugins/plugin-development.md` | 插件架构与开发 |
| `docs/testing.md` | 测试约定 |
| `docs/ops-manual.md` | 运维 |
| `docs/benchmarks.md` | 性能数据 |
| `sample/README.md` | 示例项目说明 |

> `docs/dev-guide.md` 为开发手册（日常开发 + 内部实现走读已合并），
> 命令与结构以本文件及代码为准。
