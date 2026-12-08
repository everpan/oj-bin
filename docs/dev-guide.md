# 开发手册（Developer Guide）

`only-js`（代号 **oj**）是一个基于 Rust + `deno_core` 的低代码后端框架，把 JS/TS 运行时（V8）
嵌入 Rust。业务逻辑以 JS/TS「handler」编写，使用注入的全局对象（`json` / `db` / `http` /
`kv` / `blob` / `bus` / `es` / `fetch` / `log` / `ws` / `plugins` / `cert` / `jwt` /
`bcrypt` / `crypto` / `finish`）。Rust 侧捕获统一的 `{code,msg,data}` 信封（即统一响应外壳），
由 HTTP 服务写回。数据库、KV、对象存储、事件总线、ES 等后端能力在启动时作为 **cdylib 插件**
通过 C-ABI FFI 契约（`oj-plugin-ffi`，ABI 12）加载。

这份文档写给**要改 oj 本身**的人（框架开发者）。只想用 oj 写业务接口的，去读
[user-manual.md](user-manual.md)。

本文合并了原日常开发手册与 `oj serve` 内部实现走读两份文档：既覆盖**日常开发**
（环境、构建、写 handler、Rust 侧嵌入 API、加 op、测试、调试），也覆盖**内部实现**
（执行模型、关键模块深读、安全模型、设计权衡）。文中「装配期」指启动时把配置、插件、
路由拼起来的阶段；「fail-fast」指发现问题立刻报错退出；「桥（bridge）」指 Rust 与 JS
运行时之间的那一层（`src/bridge/`）。JS 全局对象完整参考见
[devkit/api-manual.md](devkit/api-manual.md)（类型权威 `global.d.ts`），插件开发另见
[plugins/plugin-development.md](plugins/plugin-development.md)，部署运维见 [ops-manual.md](ops-manual.md)，
性能数据见 [benchmarks.md](benchmarks.md)，OIDC 实现走读与接入手册见
[oidc-implementation.md](oidc-implementation.md) / [oidc-integration.md](oidc-integration.md)。

---

## 1. 环境与构建

第一次把本仓库编译起来、或被构建问题卡住时读这节。

- Rust toolchain（edition 2024）。`deno_core 0.411` 依赖 `rusty_v8`，首次编译需下载预编译 V8
  静态库（网络受限时设 `V8_FROM_SOURCE=0` 让它走预编译包；**切勿**从源码编译 V8）。
- 关键依赖（根 `Cargo.toml`）：
  - `deno_core 0.411` / `deno_error 0.7` / `deno_ast 0.53`（TS 转译）。
  - deno 扩展族（WHATWG 面）：`deno_web / deno_webidl / deno_fetch / deno_net /
    deno_websocket / deno_permissions / deno_tls`（v0.1.7 WS 客户端 + v0.1.8 fetch；
    注册与坑见 `bridge::ws_client_extensions`）。
  - `sqlx 0.9`（any + sqlite + runtime-tokio）、`sea-query 1.0`（安全 SQL 构造器）。
  - `tokio-tungstenite 0.30`、`notify 8`、`object_store 0.14`（aws）。
  - `libloading 0.9`（插件 dlopen）。

**禁止 debug 构建**：`.cargo/config.toml` 无法用 alias 覆盖内建 `build`，故 `cargo build`
靠**约定**等价于 `--profile release`。所有脚本/CI/工具一律 `--release`；debug 的
`rusty_v8` 静态库不可用。日常只用 `cargo build --release`（或 `cargo xtask build`）。

#### Windows：先配 MSVC 构建环境

Windows 上有一处**必踩**的构建前置，且此前只写在 CI 里（本地无从知晓，构建会直接失败）。

`oj-bus-kafka` 依赖 `rdkafka` → `rdkafka-sys`，后者在 Windows 上经 CMake 从源码编
`librdkafka`（feature `cmake-build` 仅 Windows 启用）。裸机上必然失败于：

```
CMake Error: Could not create named generator Visual Studio 18 2026
```

原因是 `rdkafka-sys` 探测到 VS 后**硬编码** `-G "Visual Studio <版本>"`，而本机 CMake
若不认识该生成器名就直接 abort。此外还有两处（CRT 混链、Git 的 `link.exe` 遮蔽）需要处理。

**用脚本配好环境再构建**（这是 CI `.github/workflows/plugin-matrix.yml` 中那三步的本地等价物）：

```bash
# Git Bash / MSYS2（必须 source，变量才留在当前 shell）
source scripts/windows-msvc-env.sh
cargo xtask build
cargo test --workspace --release
```

```bat
rem cmd.exe / PowerShell：脚本把命令包在配好的环境里跑
scripts\windows-msvc-env.bat cargo xtask build
scripts\windows-msvc-env.bat cargo test --workspace --release
rem 无参数则进入一个已配好的 shell
```

脚本做三件事（均**不覆盖**你已显式设置的值）：

| 设置 | 作用 |
|---|---|
| `CMAKE_GENERATOR=NMake Makefiles` | 用与 VS 版本解耦的生成器，绕开上面那个 CMake 报错 |
| `_CL_=-MT` | librdkafka 强制静态 CRT，对齐 `.cargo/config.toml` 的 `+crt-static`（否则 LNK4098 / `__imp__*` 悬空） |
| 移开 Git 的 `usr/bin/link.exe` | 它会遮蔽 MSVC 链接器 → `missing operand after ...`。**改名**为 `.disabled` 而非删除（那是你的 Git 安装，且在仓库外）；恢复：`ren link.exe.disabled link.exe` |

脚本会自动定位 `vcvars64.bat`（先 `vswhere`，再遍历常见安装路径），所以**普通
PowerShell/cmd 里也能用**，不必先开 VS 开发者命令行。它解决不了的是「没装 C++ 工作负载」
——那需要装「使用 C++ 的桌面开发」。

> 修改 CI 里那三步时请同步本脚本，反之亦然（两边是同一条知识的两份落地）。

### 常用命令

```bash
cargo build --release        # 发布构建（等价 cargo build，按约定）
cargo fmt --check            # 格式门禁（cargo fmt 自动修复）
cargo clippy --release --all-targets -- -D warnings   # lint 门禁
cargo test --release --workspace        # 全部测试（根 crate + oj e2e + 插件；CI 同款。
                                        #   个别平台 SIGSEGV 时才按 workflow 的
                                        #   skip_infinite_loop 开关跳过，不再全局跳过）
cargo test --release -p oj   # 单测 + e2e
cargo test --release -p serve  # serve 单测
cargo test --release -- --nocapture    # 看 tracing 输出
cargo build --benches        # 编译 criterion 基准（不跑）
cargo bench                  # 跑基准（benches/bridge.rs，**必须 release**）
cargo llvm-cov --workspace --summary-only   # 覆盖率（需 cargo-llvm-cov；V8 需 llvm-cov）

# 前提：cargo xtask build 产出 bin/oj（编译产物，跨环境一致，不依赖 cargo 调用方式）
./bin/oj serve -c sample/config.yaml --api-path sample/src   # 启动服务（模式自动判定）
./bin/oj build -d sample/src -o sample/dist                   # 构建模块产物
./bin/oj test -c sample/config.yaml --format human            # 进程内 *.test.ts 运行器
./bin/oj migrate / test fixture / schema diff   # 迁移 / 演示数据 / schema 对账
# 子命令全表见 oj/src/args.rs 与 docs/cli2.md

# 真服务集成测试（默认 #[ignore]，env 门控，见 §12）
OJ_TEST_REDIS=redis://127.0.0.1:6379/1 cargo test --release --workspace -- --ignored
```

### oj CLI 与 xtask

```bash
cargo xtask bin                    # 构建 oj（release）并拷入 bin/oj
cargo xtask plugin <name>          # 构建 oj-<name>（release）并拷入 bin/plugins/<host-triple>/
cargo xtask plugin <name> --check  # 预检（ABI / 身份 / semver / 符号）
cargo xtask build                  # 构建 oj + 全部第一方插件（release），统一归置 bin/
```

所有编译产物归置到 `bin/`：`bin/oj` 与 `bin/plugins/<host-triple>/`（发行布局与插件加载器
默认发现路径同形）。

---

## 2. 项目结构（workspace 布局）

要改代码先知道东西放在哪。这节是仓库地图。

```
Cargo.toml            # [workspace] members = ["serve", "oj", "oj-plugin-ffi", "plugins/*", "tools/xtask"]
src/                  # crate: only-js（lib）——核心执行层（纯 lib，无 bin；build.rs 仅生成扩展 JS 内嵌表）
├── lib.rs            # 导出 bridge + config
├── config.rs         # 配置加载：server{host,port,api_prefix,timeout,pool_size,app_path,…} + ws{max_connections,workers_per_route,idle_linger_ms} + db/redis/blob/es/broker/plugins 映射
└── bridge/           # JS 运行时与 SDK（无 axum/http 依赖，纯执行层）
    ├── mod.rs        # Bridge / StableState / ReqState / Capture + extension! 注册全部 op
    ├── bootstrap.js  # JS 全局对象装配（ESM，必须 7-bit ASCII）
    ├── runtime.rs    # JsRuntime 生命周期 + RuntimePool（max_idle=16）+ KillSwitch 超时熔断
    ├── loader.rs     # HandlerStore（嵌入 map / FS 目录，嵌入与测试场景用）
    ├── module_loader.rs # ModuleLoader trait 实现：import 解析、CJS 包装、ensure_within
    ├── transpile.rs  # deno_ast TS→JS 类型剥离 + mtime-keyed TranspileCache
    ├── registry.rs   # deno_core op 注册
    ├── http.rs       # RequestInfo{method,params,query,headers,body}、export_bytes
    ├── envelope.rs   # {code,msg,data} 信封、HTTP 状态映射
    ├── json.rs       # json.ok/fail/header ops
    ├── db.rs / query.rs / accessor_sqlx.rs   # 数据访问 + 安全查询构造器（SchemaRegistry 白名单）
    ├── db_backend.rs # DbBackend 注册表（内置 sqlite/memory + 插件 db 工厂；scheme 认领）
    ├── kv.rs         # KVStore trait + 内置 InMemoryKV 兜底（真 Redis 迁插件）
    ├── bus.rs        # 订阅发布总线：内置 local Bus + EventBroker trait（插件 kafka/rabbitmq）
    ├── es.rs         # EsBackend trait + 内置 reqwest 实现（oj-es 插件经 FfiEsBackend 适配）
    ├── blob.rs       # BlobBackend trait + LocalBlob 内置（s3 迁插件）
    ├── cert.rs / crypto.rs / auth.rs / guard.rs   # cert 全局、jwt/bcrypt/crypto ops、鉴权
    ├── log.rs / ws.rs / inspector.rs   # 结构化日志、WS op、DevTools 桥（fetch 走 deno_fetch
    │                                    # 扩展，无独立模块；另有 mail/mq/ldap/oidc/sql_trace/
    │                                    # task_pool/stream/vars/broker 等轴模块，未逐一列出）
    ├── frame_pool.rs  # WS 帧池：Scheduler（per-conn 保序）+ W 无状态 Worker + Rust 会话表
    ├── ffi.rs        # 全部 unsafe 收敛（load_forget dlopen）+ FfiXxxBackend 适配器层
    └── plugin_loader.rs # PluginLoader：四级路径解析 + 清单/扫描双模式 + ABI 门禁 + AXES 逐轴 dlsym
oj/                   # CLI 二进制：serve / build / test（子命令 fixture）/ migrate / schema / secret / exec / openapi
├── main.rs / lib.rs  # entry + CLI lib
├── args.rs           # CLI（clap derive：Cli/Commands + 到 ServerArgs/BuildArgs 的映射）
├── manifest.rs       # manifest.yaml 解析 + module/version 白名单 + manifests.yaml 锁读写
├── pack.rs           # 确定性 tgz 打包（mtime=0/mode 0644/排序 → 同输入同字节）
├── build_cmd.rs      # build 子命令：按模块版本目录构建（转译+minify/routes.js/锁/tgz）
├── serve_cmd.rs     # serve 子命令：start() + 模式自动判定 + release 聚合 + 插件装配
└── tests/e2e.rs      # 端到端验收（UC-1…15）
serve/                 # crate: serve（axum HTTP 层）
├── lib.rs            # axum app 装配 + 前置管线 + 静态站点兜底 + serve_router
├── auth.rs           # JWT 核心：Claims 签验、匿名匹配、session（KV）
├── routes.rs         # directory-mirror URL → handler 映射
├── actor.rs          # JsActor：线程化执行、Send bridge 工厂
├── certificate.rs    # 证书验签与状态判定（valid/grace/expired）
└── ws.rs             # WebSocket：闸门 + js_route/mirror_routes + frame_loop（帧池连接侧）
oj-plugin-ffi/        # crate: FFI 契约（宿主与插件唯一共享；repr(C) 类型 + ABI_VERSION=12）
plugins/              # 10 个 cdylib 插件：oj-es、oj-db-mysql、oj-db-postgres、oj-blob-s3、
                      #   oj-bus-kafka、oj-bus-rabbitmq、oj-kv-redis、oj-auth、oj-mail、oj-ldap
tools/xtask/          # crate: cargo xtask bin/plugin/build 构建 + 归置到 bin/
tools/oj-cert/        # 证书生成小工具 crate（gen/renew，sign_jws 单一事实来源）
tests/plugins/mini/   # 演练加载/ABI/panic 路径的 cdylib 测试夹具
sample/               # 示例应用（config.yaml + src/ + dist/ + tests/ + global.d.ts）
bin/                  # 编译产物目录（bin/oj + bin/plugins/<triple>/，不入库）
benches/bridge.rs     # criterion 基准
```

依赖分层：`bridge`（纯执行，不依赖 HTTP 框架）← `serve`（axum 路由 + actor）← `oj`（CLI 装配）。
插件侧只依赖 `oj-plugin-ffi` + 各自后端 SDK，脱离宿主 workspace 可独立编译。
外部后端（mysql/postgres/s3/kafka/rabbitmq/redis）一律经插件提供，core 只留内置兜底
（sqlite/memory/local Bus/InMemoryKV）。

---

## 3. 执行模型（数据流）

一个 HTTP 请求从进来到变成 JS 调用、再变成响应，走的完整路径。排查「请求到底死在哪一环」
时按这张图对照。

```
HTTP 请求
  └─ serve/lib.rs handle：依次 路由表 lookup（matchit）→ dev 目录镜像兜底（routes.rs）
     → 静态站点（legacy `server.app_path` 或 v0.1.27 多站点 `server.static_sites`，
        最长前缀命中、站内 miss 不跨站，仅 GET/HEAD）→ 404
       └─ 命中 api 文件 → 交给 JsActor
            └─ serve/actor.rs：线程化执行（Send bridge 工厂），池化 JsRuntime
                 └─ bridge：driver 模块 file:///oj/driver/{N}.js（AtomicU64 递增）
                      const m = await import(spec);   // side module 触发 TLA
                      const fn = m.default?.[method];
                      if (typeof fn !== "function") json.fail(405, msg);
                      else await fn();
                      └─ bridge/transpile.rs：TS→JS 类型剥离（mtime-keyed 缓存）
                           └─ bridge/module_loader.rs：import 解析（相对/裸/CJS）
                                └─ deno_core JsRuntime：mod_evaluate + run_event_loop
```

关键点：

- **一个 JsRuntime 一个 main module**，driver 不能是 main；所有用户模块走 side module，
  driver 内 `await import(spec)` 触发顶层 await。
- **两级缓存**：`TranspileCache`（path→(mtime, JS)）+ V8 module cache（靠 mtime 版本化
  specifier `?v=<mtime-nanos>` 实现「改文件即失效」）。
- **KillSwitch**：超时用 `v8::IsolateHandle::terminate_execution` 强杀。`checkout_armed` 取
  线程安全句柄（**不是**裸指针：`OwnedIsolate` 包装地址 ≠ 真实 isolate 指针，手转裸指针会
  SIGSEGV）。被杀的 runtime 直接丢弃（不回池），HTTP 返回 408。这是对 `while(true)` 等
  死循环的唯一可靠熔断手段。

---

## 4. 写 handler（JS/TS）

给框架加功能前先弄清 handler 的执行契约。这节也含 SQL 注入红线（必读）。

handler 是 ESM 源码（dev 模式 `.ts` 按需转译，release 模式服务 `oj build` 产物 `.js`）。
**目录镜像路由**：`src/user/profile/detail/api.ts` → `/v1/api/user/profile/detail/`。
`api.ts` 导出 `get`/`post`/`put`/`del`/`patch`/`head`/`options`（HTTP 方法同名，`DELETE`→
`del`）。目录段写整段 `_name_` 即路径参数（v0.1.27，`_id_/` → `{id}`，避免 `{}` 进文件
路径，谓词见 api-manual 路由章）。也可选 `get.route = "{id}"` 声明路径参数（matchit 语法，
挂载后**替换**目录镜像路由；参数段不得混字面，`{*path}` 至少匹配一段）。handler **必须调用
一次** `json.ok` / `json.fail` / `finish` 才能完成会话；顶层可直接 `await`（event loop 由
driver 泵至 Promise 落定）。

同目录可放 `ws.ts` 产生一条 WebSocket 路由：连接升级后按**生命周期钩子**执行：
`export default { connection, message, close, error }`（connection 一次、message 每帧、
close 收尾，详见 [devkit/api-manual.md](devkit/api-manual.md) §ws.ts）；
`bus.subscribe` 只在 WS 钩子内有意义。执行模型为**帧池**（v0.1.10）：每路由
`ws.workers_per_route` 个无状态 Worker 共享执行，连接状态放 `sess.state`
（可 JSON 序列化），`ws.max_connections` 闸门超限返 503。

JS 全局对象速查（以 `src/bridge/bootstrap.js` 挂载为准；完整签名以
[devkit/api-manual.md](devkit/api-manual.md) 与 `sample/global.d.ts` 为权威）：

| 全局 | 用途 | 关键点 |
|---|---|---|
| `json.ok(data)` / `json.fail(code,msg,data?)` / `json.header(n,v)` / `json.raw(data)` | 信封与响应头；`raw` = 裸 JSON 200（无信封，对外标准协议端点用） | `code<=0` 映射 500；HTTP 状态 = `code` |
| `db` / `DB(name)` | 数据访问；`db === DB("default")` | 未配置的名字返回 `undefined` |
| `db.query / exec / stream / table / tx` | 原始 SQL / 安全构造器 / 事务 | 标识符走白名单、值参数化；`tx` 回调式，resolve 提交 throw 回滚 |
| `db.stream(sql, params?, {onRow,signal})` | **流式查询**（v0.1.37）：逐行拉取大结果集 | 回调形态（配 `json.stream` 边收边写）或 `for await`；仅非事务目标；核心 SqlxAccessor 与第一方 db 插件（ABI 10 vtable 批量 pull）真流式，第三方未实现槽位回落全量 |
| `http.method/params/query/headers/body/tenantId/user/files` | 只读请求上下文（懒 Proxy） | `param(name, def?)` 路径优先、query 兜底 |
| `kv` / `redis` | KV：`get/set/del/expire/incr` | 同源同面；oj-kv-redis 真连，未配回落内存 KV |
| `blob(name?)` | 对象存储：`put/get/del/url/contentType/uploadUrl/copy/move/readRange` | `blob:` 段启用；下载走 `{base}/blob/{key}`（local 内联支持 Range 206）；直传 `PUT {base}/blob/{key}`（v0.1.30）；multipart 大文件流式直落 blob + `http.files[i].key/url`（v0.1.38，ABI 10 `put_stream_*`）；`copy`/`move`/`readRange` 为服务端搬运与区间读（v0.1.47，ABI 11）：`copy` 保留 src、`move` 删 src、`readRange` 短读截断（越尾只给实际剩余字节、offset 过尾给空数组） |
| `bus.publish/subscribe/kind` | 事件总线 | HTTP 发布、WS 订阅；`kind()` 是异步 op |
| `es.search/index/del` | Elasticsearch 薄客户端 | `es:` 段启用，未配置报错 |
| `fetch(url, opts?)` | WHATWG Fetch（deno_fetch：流式 body / AbortController） | SSRF 防护未做（出网白名单/内网阻断，见「仍开放」） |
| `log.debug/info/warn/error(msg, ...kv)` | 结构化日志（tracing） | 交替键值对 |
| `cert.generate/renew` | JWS 证书签发/续期（Rust RSA） | 纯内存，不落盘 |
| `jwt.sign/verify` + `jwt.accessDuration/refreshDuration` | JWT 签发验签 | 密钥/时长装配期注入；claims 固定 `{sub,roles,iat,exp}` |
| `bcrypt.hash/verify` | 密码哈希（`spawn_blocking`） | 不依赖 `auth:` 段 |
| `oidc.sign/verify/jwks` + `oidc.issuer/rp/clients` | RS256 JWS 原语 + 装配期配置 | `oidc:` 段启用；私钥留在 Rust（`src/bridge/oidc.rs`） |
| `crypto.sha256Hex / randomHex / getRandomValues` + 全局 `atob/btoa` | 摘要与随机数；wasm 胶水面（v0.1.30） | `getRandomValues` 为 oj 实现（原生不存在）：TypedArray view、≤65536 字节/次 |
| `ws.send/close` + `ws.join/leave/broadcast/roomSize` | WS 生命周期钩子内的主动发送/关闭控制（HTTP 路径 no-op）；房间原语（v0.1.30） | 仅 WS 连接内有意义；broadcast 除己语义，跨实例扇出走 bus |
| `plugins()` | 已装配插件自省 | 同源 `GET {base}/plugins`；db 轴插件另有 `caps`（方言能力位，v0.1.88） |
| `finish()` | 标记会话完成但不写响应 | 少用 |

另有 `__ojRequire(name, referrerPath)`（CJS 互操作，模块加载器内部使用，业务代码不直接调）。

### 查询构造器（`db.table(...)`）

`db.table(name)` 返回构造器：`select(cols)`、`where(cond)`（可链多次，多个 where 之间 AND）、
`orderBy([{field,dir}])`、`limit(n)`（隐式值 `db_query.default_limit` 默认 100、clamp 上界
`db_query.max_limit` 默认 1000，均可配）、`offset(n)`、`all()`。
条件 `{field, op, value}`：`op` ∈ `eq/ne/gt/gte/lt/lte/in/like/isNull`（`in` 的 value 为数组，
`isNull` 不需 value）。**白名单**：`table` 与 `field` 必须先在 `SchemaRegistry` 声明，否则报
`unknown table/column`；排序列须 `is_sortable`。

```js
await db.table("order")
  .select(["id", "amount"])
  .where({ field: "user_id", op: "eq", value: 1 })
  .where({ field: "amount", op: "gte", value: 100 })
  .orderBy([{ field: "amount", dir: "desc" }])
  .limit(50).all();
```

### SQL 注入红线（必须读）

- **标识符**（表名/列名）**绝不**来自 JS 字符串拼接。只能来自 `SchemaRegistry` 白名单
  （经 `db.table(...)` 构造器）。
- **值**通过绑定参数传递：构造器的 `value`（`db.table("user").where({ field: "id", op: "eq", value: id })`）或原生 `db.query("... where id = $1", [id])`。
- 占位符风格随底层驱动而定：`$1`（Postgres）/ `?`（MySQL、SQLite）。

---

## 5. 在 Rust 侧使用 Bridge（嵌入 / 测试）

给 oj 写单元测试、或把 oj 嵌进自己的 Rust 程序时读这节。

`Bridge` 是核心执行入口：oj serve 用它跑 handler；单测与嵌入场景直接构造。公开 API
（`src/bridge/mod.rs`）：

```rust
use std::sync::Arc;
use only_js::bridge::{Bridge, InMemoryAccessor, InMemoryKV, RequestInfo, SchemaRegistry};

// 单 db：注册为 dbs["default"]（等价 DB("default")）。
let db = Arc::new(InMemoryAccessor::new());
db.seed([serde_json::json!({"id": 1, "name": "ever", "age": 18})]);
let registry = SchemaRegistry::new().table("user", Some("id"), &["id", "name", "age"]);
let b = Bridge::with_opts(db, Arc::new(InMemoryKV::new()), registry, false);

// 注入请求上下文执行；run(src) 等价 run_with(src, RequestInfo::default())。
let cap = b.run_with(r#"
    db.table("user").select(["id","name"]).where({field:"age",op:"gte",value:18})
      .all().then((rows) => json.ok({ users: rows }))
      .catch((e) => json.fail(500, String(e)));
"#, RequestInfo { method: "GET".into(), ..Default::default() }).await?;

println!("status={} body={}", cap.status, String::from_utf8_lossy(&cap.body));
```

构造族（依赖倒置，传接口而非实现）：

- `Bridge::new(db, kv)` —— 便捷形式：空注册表、`inspect=false`。
- `Bridge::with_opts(db, kv, registry, inspect)` —— 单 db。
- `Bridge::with_dbs(dbs, kv, registry, inspect)` —— **全量命名 DB 构造期注入**（无
  `"default"` 键时取第一个补位）。
- `Bridge::with_dbs_and_loader(..., loader, extras)` —— oj serve 专用：模块加载器 +
  `Extras`（blob/es/bus/plugins/modules 等可选能力）。

执行族：`run` / `run_with` / `run_with_timeout`（超时返回 `RunError::Timeout`）/
`run_named`（按 HandlerStore 名执行）/ `run_module`（按模块路径执行，oj serve 主路径）/
`run_ws`（HTTP 超时执行；WS 自 v0.1.10 改走帧池：`ws_connect` 预载钩子 + `frame_pool.rs`
逐事件 `ws_event` 派发）/ `prewarm`。返回 `Capture { status, headers, body }`。

**状态模型（重要）**：

- `StableState`（`Arc`，跨请求共享）：`kv` / `dbs` / `client` / `registry` / `blobs` / `bus`
  / `es` / `modules` 等。**一经 runtime 池共享即不可变**：命名 DB / blob / es / 模块上下文
  都必须在**构造期**传入（早期版本的 `set_db_accessors` 已删除：池化后 `Arc::get_mut`
  必 panic）。
- `ReqState`（每请求，存 `OpState`）：`req` / 事务句柄 / 响应捕获。每次借出 runtime 时
  整体 `reset(req)`。
- 两者分离使 `JsRuntime` 可池化复用（`RuntimePool`）。**切勿**把跨请求可变的共享状态塞进
  `ReqState`。

`HandlerStore`（`loader.rs`）仍服务于**嵌入与测试场景**：`from_embedded(map)`（编译期嵌入，
配 `set_handlers` + `run_named`）与 `MDM_HANDLER_DIR` 环境变量（FS 目录 + notify 监听）。
oj serve 的 handler 加载走 `module_loader.rs` + `run_module`（见 §7）。

---

## 6. 接入真实数据库（SqlxAccessor）

写测试要连真库、或嵌入场景要接 MySQL/PG 时读这节（生产部署走插件，不走这条路）。

`SqlxAccessor` 实现了 `DataAccessor`，以 `sqlx::any::Pool<Any>` 驱动无关接入
MySQL/PostgreSQL/SQLite（生产部署经 **oj-db-mysql / oj-db-postgres 插件**接入；直接用
`SqlxAccessor` 属嵌入/测试场景）。驱动安装（`install_default_drivers`）内聚于 `connect`。

```rust
use only_js::bridge::SqlxAccessor;

let db = SqlxAccessor::arc("postgres://user:pass@localhost/oj").await?; // Arc<dyn DataAccessor>
let db2 = SqlxAccessor::connect("sqlite:///tmp/oj.db").await?;          // Self，再自行 Arc
```

- 占位符风格见 §4。构造器经 sea-query 的方言 `QueryBuilder` 生成驱动原生 SQL；裸 SQL 直连
  非 PG 驱动时注意 `$N` 与 `?` 的差异。

---

## 7. 模块加载与热重载（oj serve）

import 解析报错、热重载不生效、dev/release 行为不一致时读这节。

现行加载链路在 `module_loader.rs` + `transpile.rs`：

- **ESM/CJS 双支持**：handler 与项目内模块按 ESM 解析；CJS 依赖（node_modules）经
  `__ojRequire` 同步互操作。
- **版本化缓存**：模块 specifier 带 `?v=<mtime-nanos>`，文件变更即自然失效缓存，无需清理
  模块图。
- **TS 转译**：dev 模式 `deno_ast` 剥类型按需转译，结果按 mtime 全局缓存，可选 minify。
- **热重载**：oj serve dev 模式用 `notify` 监听源码树，变更后按上述 mtime 版本化天然生效。
- **release 模式**：服务 `oj build` 产出的 `dist/`（预转译 JS + `routes.js` +
  `manifests.yaml` 版本锁），不转译。

模式自动判定（`oj/src/serve_cmd.rs` 的 `is_release`）：目录含 `dist/manifests.yaml` ⇒
release，否则 dev。命令与构建产物见 `./bin/oj --help` 与 [cli2.md](cli2.md)。

### 模块索引 ModuleIndex（v0.1.85，`src/bridge/module_scan.rs`）

`--module-root <dir>` 的递归发现收敛在单一事实源 `ModuleIndex { base, modules:
BTreeMap<name, ModuleEntry{root, version, prefix}> }`（`resolve_roots(root, recursive,
skip)` 构造，`recursive=false` 即今日平铺语义、`true` 即递归发现）：

- **递归发现**（`scan_recursive`）：含 `manifest.yaml` 即命中并停止深入（模块根互不
  嵌套）；跳过 `node_modules`/点目录、不跟随目录 symlink，深度/命中数有上限；
  命中 0 个即报错（显式指定却空扫 = 配置错误，防 CI 假绿）。
- **身份两名字**：`name` = 身份（产物目录/锁键/tgz/别名首段/位置参数），`prefix` = 仅
  URL 前缀（缺省 = name，可含 `/`）。递归模式下 `name` 不再受「== 目录名」约束，故
  name/version/prefix 在发现期即过白名单（它们进产物目录名与路由 pattern）。
- **装配注入一次**：`StableState`/`Extras` 持 `Option<Arc<ModuleIndex>>`（默认 None =
  今日语义），`RouteTable` 亦持一份；loader 的 `#/m/x` 解析、`serve`/`openapi` 的 dev
  路由建表、`build_cmd`/`checks`/`manifest` 的目录发现全部走索引（OCP：消费者不重新
  推导布局）。
- **dev/release URL 一致**：dev 路由 pattern 由 `index.locate(file)` → 模块
  `prefix` + 模块内相对目录拼出（`serve/src/routes.rs::dev_rel`），与 build 期
  `rel_pattern` 同口径；不带 `--module-root` 时回退今日 `strip_prefix(root)`。
- **S008**：模块根之下再出现 `manifest.yaml`（嵌套会改写别名锚点）→ `stray_manifests`
  报错。

### import 解析细节（module_loader.rs）

- `resolve_inner`：已是绝对 `file://` URL 直接返回（**不再 `ensure_within`**。这是信任模型：
  内部生成的 specifier 可信，外部请求体/路径才需钳制）。
- `resolve_relative`：`./` `../` + 补全 `.ts`→`.js`→`/index.ts`→`/index.js` + 词法归一化 `..`。
- `resolve_alias`：导入别名。`#x` 锚在**本模块根**、`#/m/x` 锚在 **src 根**。模块根由
  `module_root_of` 从引用方目录向上找最近的 `manifest.yaml` 祖先（以 project_root 为界）
  派生，因此 dev（`src/<m>/`）与 release 产物（`dist/<m>-<v>/`，manifest 原样复制）语义
  天然一致，不需要把 api 根路径穿透到装配点。别名路径禁 `..`/空段；引用方在 `node_modules`
  内不启用（不劫持第三方包的 `package.json#imports` 语义）；模块外（tests 目录 / 任务池）
  无锚点 → 明确报错。`oj build` 侧用**同一份探针**实化（见 `build_cmd::resolve_to_segs`），
  故 dev/release 命中同一文件。v0.1.85：`#/m/x` 的 `m` 经 `ModuleIndex` 按 **manifest
  `name`** 解析（递归发现下与目录名脱钩）；命中即从尾路径消费首段再锚到该模块根。
- `resolve_bare`（v0.1.30 重写）：裸 specifier 从当前文件目录逐级向上找
  `node_modules/<pkg>`（至 project root；**不 realpath**——pnpm 符号链接布局直读），
  按 `package.json` `exports` 封闭语义解析（条件对象/子路径键/`./x/*` 模式/数组 fallback；
  未命中报错不回落 legacy），无 `exports` 才走 `module`→`main`→`index.js`。
  ESM 侧 `import` 条件、CJS 侧 `require` 条件（`resolve_bare_mode`）。
- `wrap_cjs` / `looks_cjs` / `op_resolve_cjs`：CJS 互操作（`module.exports`→`default`，
  `require` 走 `__ojRequire`，进程级缓存）。v0.1.30 起相对 `require("./x")` 可用：
  候选 `.js/.json/index.js`、JSON 模块、循环 require 返回部分 exports（`__ojCjsRun`
  注册表）、内建明确报错。
- `ensure_within`：两侧都 `canonicalize` 后做前缀判断，拒绝逃逸。macOS `/var` vs
  `/private/var` 的符号链接差异已处理。

另有运行时扩展点 **`ext_boot.js`**（详见 §8.3）。

---

## 8. 关键模块职责（深读）

改 bridge 内部之前，先在这节找到对应模块的边界与已踩过的坑。

### 8.1 http.rs / envelope.rs / blob.rs —— 请求、响应与对象存储

- `RequestInfo { method, params, query, headers, body, tenant_id, user, files }`（`params` 在
  目录镜像路由下恒空）。multipart 时 `files: Vec<UploadedFile{field,filename,content_type,bytes}>`，
  文本字段并入 `body`（`{name: value}`）；`op_http_file` 按索引取字节（async + `#[buffer]`
  返回，sync buffer-return 在 fast-call 路径会卡死）。
- `export_bytes`：空 body → `Value::Null`；可 JSON 解析 → 解析后的 `Value`；否则 UTF-8 字符串。
- 信封 `{code,msg,data}`：`code<=0` → 500；HTTP 状态 = `code`（`code>0`）。
- `blob.rs`：`BlobBackend` 统一契约（put/get/del/url/content_type/serve），local/s3 双驱动可
  替换。local 用 object_store `LocalFileSystem` + `<key>.ct` sidecar 持久化 Content-Type；
  s3 用 `AmazonS3`（具体类型才能拿 `Signer` presign）+ GET 15min → `serve` 返回 302。
  `valid_key` 逐段白名单（`.`/`..`/`\`/NUL/空段拒绝）；下载路由 `decode_blob_key` 先
  percent-decode 再校验。`Extras { blob, bus, es }` 是 bridge 构造期扩展点终态（构造期注入，
  `StableState` 内不可变 Arc）。

### 8.2 bootstrap.js —— JS SDK globals 装配

`json.ok` 在 JS 侧 `JSON.stringify` 后交 Rust 拼接信封，省一次 serde_v8 反序列化。
`http` 是**每请求惰性 Proxy**（`op_http_info()`）；`db === DB("default")` 由 JS 侧 `dbCache`
Map 保证同源。

事务（db.tx）：活跃事务存 `ReqState.tx`（`Arc<ActiveTx>`，故 ReqState 不再 Clone）。
query/exec/query_build 按 `resolve_target` 路由（本库 tx 会话 / 他库报错 / 无 tx 走池）。
`Bridge::finalize_tx` 在三条成功路径 checkin 前保底回滚未完结事务。

流式查询（db.stream，v0.1.37）：`op_db_stream_open` 解析目标（拒绝事务）→ `DataAccessor::stream_query`
（默认实现报"不支持，需 ABI 10"）→ 后台 pump `tokio::select!` 逐行投递到 unbounded mpsc，
同时监听 `Arc<Notify>` 取消信号；`ReqState.db_streams` 是每请求流注册表，`reset()` 换全新
`Arc`，跨请求不串号。JS 侧 id 惰性 resolve（open 是异步 op 返回 Promise），id 用 `f64`
传递（op2 原生整型/`#[serde]` 序列化异常的规避，见 `src/bridge/db.rs`）。

前置管线：`serve::Pipeline` 是 handle() 进 JS 前的单一扩展点（租户/鉴权/blob 已接入，后续
只加字段不改编构）。提取/守卫逻辑在 run 闭包的 async 块开头，失败走
`fail_response(400/401, …)` 信封。鉴权端点（login/refresh/logout）是普通业务路由而非内置
路由；blob 下载是内置公开路由（auth 之后、路由表 lookup 之前，免鉴权）。
`max_upload` 双闸：axum `DefaultBodyLimit::max(2x)` 兜 2x 外裸 413，handle() 内
`body.len() > max_upload` 出信封 413。

角色鉴权（handler 内按 `http.user.roles` 自行判定）是刻意不加框架层的。路由级 RBAC 等
真需求出现再议（YAGNI）。

#### ext_boot.js —— bootstrap 的运行时补充

`bootstrap.js` 编译期嵌入，改它要重编二进制。`ext_boot.js` 是**运行时**补充：装配期探测
`<config_dir>/ext_boot.js`，冻结 `versioned_specifier`（`file://…?v=<mtime>`）存进
`StableState.boot`；`RuntimePool::checkout` 内每个**新建**的 runtime 加载执行一次
（`boot_runtime`：side module + `mod_evaluate` + `run_event_loop`，顺序同 `run_side_driver`）。
用户侧用法见 [devkit/api-manual.md](devkit/api-manual.md) §6 末；设计与评审依据见
`docs/superpowers/specs/2026-09-02-ext-boot-design.md`。

实现时必须守住的不变量（每条都对应一个已踩过或已论证的坑）：

- **boot 只在 `checkout` 一处调用**。它是唯一的借出入口，「借出的 runtime 一定已 boot」
  才有单点保证。`oj test` 不走池（直接 `JsRuntime::new`），故单独补调一次。
- **运行期 boot 失败返回 `RunError`，绝不 panic**。actor 线程在 `block_on` 里 panic 会
  永久杀死该 worker，pool_size 个 actor 会被逐个耗尽。
- **启动期必须显式 `prewarm`**（`App::from_config`，建表之前）。否则 boot 错误只能借
  dev 内省间接暴露，而 `bridge_introspector` 会把线程 panic 吞成路由 failure，装配层只
  warn 不致命，最终表现为「路由全空、服务照常监听」。
- **boot 期 arm 看门狗**（`BOOT_TIMEOUT`，2s）。同步死循环不归还执行器，
  `tokio::time::timeout` 无效，只能靠 `terminate_execution`。且 `fired` 必须先于
  `result` 判定，否则超时被 `Core` 分支抢先、误报 500 而非 408。
- **失败的 runtime 兜底跑一轮 `run_event_loop` 再丢弃**。未轮询完 event loop 的 isolate
  析构会触发 V8 句柄错误（本项目有 SIGSEGV 前科，见 `runtime.rs` 头注释）。
- **`idle.borrow_mut()` 的 `RefMut` 必须在 await 前 drop**。别指望 lint：
  `src/lib.rs` 是 `#![allow(clippy::all)]`。
- **boot 拿不到 `ext:` 模块**：deno_core 在 loader resolve 之后还有
  `validate_ext_module_import` 一道闸（`file://` referrer 永远过不去）。别去放行
  `resolve_inner` 的 `ext` scheme。那对全部 handler 生效，且放行也无效。

### 8.3 kv.rs / bus.rs / es.rs —— 外部状态与广播

- `kv.rs`：`KVStore` trait（get/set/del/expire/incr）双实现。**内置兜底** `InMemoryKV`
  （`RwLock<HashMap>` + tokio `Instant` 惰性过期）；真 Redis 已迁 **oj-kv-redis 插件**，
  `redis.default` 配置存在时经 FFI vtable connect（探活 fail-fast）。`redis.*` 与 `kv.*`
  同源，auth 会话也存同一 KV（`AUTH-SESSION:sha256(refresh_token)`），配真 Redis 即多实例
  共享会话。
- `bus.rs`：进程内主题广播（**local 内置**，kafka/rabbitmq 迁插件）。
  `Bus { topics: Mutex<HashMap<String, Vec<UnboundedSender<String>>>> }`，
  `publish` try_send 广播 JSON 帧并清理 closed sender（返回接收方数），`subscribe` 去重注册。
  WS 会话的帧通道经 `ReqState.req.bus_tx` 注入（`RequestInfo.bus_tx`，ws.rs frame_loop 里
  `bus_tx→resp_tx` 转发任务与 `ws.send` 同一写出通道，保序）；HTTP 上下文 `bus_tx=None` →
  `op_bus_subscribe` 报错。server 装配共享**一个** `Arc<dyn EventBroker>`（serve_cmd 注入
  Extras.bus，local 或插件 broker）。FFI 版经全局 `DELIVER_TARGETS` 按 topic 扇出，跨
  actor 池/全部 WS 连接共享语义与内置 Bus 一致（`ffi_broker_shared_across_bridges` 回归）。
- `es.rs`：`EsBackend` trait（search/index_doc/delete_doc）+ 内置 `reqwest` 实现；
  es 插件（oj-es）经 `FfiEsBackend` 适配同一 trait。`url_for` 纯函数拼
  `/{index}/_search` 或 `/{index}/_doc/{id}?refresh=true`（endpoint 尾斜杠幂等剪除）。
  index/id 白名单 `[a-zA-Z0-9_-]+` 防路径注入；响应直通（非 2xx 带 ES 返回体）；未配置 →
  `es not configured`。roundtrip 走离线 `httptest` 内存 mock ES HTTP 服务覆盖（**无需
  `OJ_TEST_ES`**——该变量不存在，见 [§12.1](#121-覆盖率测量与提升cargo-llvm-cov-实操)）。

---

## 9. DevTools 调试（inspector）

想断点调试 handler（chrome://inspect）时读这节。仅开发用。

- 构造时开开关：`Bridge::with_opts(db, kv, registry, true)`（或 `with_dbs*` 传 `true`）。
- 起服务：`only_js::bridge::start_inspector(&b, "127.0.0.1:9229".parse()?).await`：借一个
  runtime 取其 inspector 句柄并起 WS（`inspector.rs`）。未开开关则只 warn 不生效。
- 浏览器 `chrome://inspect` → 配置 `127.0.0.1:9229` → 断点/单步/看 console。
- inspector 是 `!Send`，WS 服务跑在 `spawn_local`（current_thread runtime）。
- **仅开发用**：生产构建不要开。

---

## 10. 加一个新的 op（扩展 JS SDK）

要给 handler 暴露一个新能力（新全局函数）时按这节的步骤走。

扩展点在 `src/bridge/mod.rs` 的 `deno_core::extension!` 宏与 `bootstrap.js`。

1. **写 op**（如 `src/bridge/foo.rs`）：
   - 同步 op：`fn op_foo(state: &mut OpState, #[string] x: String)`。
   - 异步 op：`async fn op_foo(state: Rc<RefCell<OpState>>, ...) -> Result<T, JsErrorBox>`。
   - 读共享状态：`state.borrow().borrow::<Arc<StableState>>()`；
     写每请求状态：`state.borrow_mut::<ReqState>()`。
   - 错误用 `deno_error::JsErrorBox::generic(msg)`，会抛给 JS 的 `catch`。
2. **注册**：在 `mod.rs` 的 `extension! { ops = [ ... foo::op_foo ] }` 加入，并加 `mod foo;`。
3. **装配 JS 侧**：在 `bootstrap.js` 顶部 `import { op_foo } from "ext:core/ops";`，
   并挂到某个全局对象。
4. **测试**：在对应模块的 `#[cfg(test)]` 加 `#[tokio::test(flavor = "current_thread")]`，
   用 `Bridge::new(...).run(...)` 验证 JS 全链路。

> `bootstrap.js` 必须保持 **7-bit ASCII**：deno_core 的 ESM 扩展要求，非 ASCII（如中文注释）
> 会触发 "Extension code must be 7-bit ASCII" panic。注释统一用英文。

### deno_core 0.411 关键 API 差异

（0.409 → 0.410 有破坏性变化，0.411 沿用；以下是与旧直觉不同的点。）

- `ModuleLoader` 现在是 **trait**（不是 struct），实现它即可接管 import 解析。
- **op2 无 `(async)`**：异步 op 用同步 op2 + `async fn` 包装的模式，不要写 `#[op2(async)]`。
- **错误类型**：`JsErrorBox`（不是 `JsError`）。
- **扩展 JS 的 ASCII 校验仅 debug 生效**：`bootstrap.js` 里中文注释在 release 可用，但
  debug 构建会因非 ASCII 报错。所以 bootstrap.js 保持 ASCII-only 注释。
- **esm specifier 命名规则**：扩展 JS 用 `ext:core/ops` 之类的命名空间，主模块不能同名。
- 单 JsRuntime 单 main module；side module 用 `load_side_es_module_from_code`。

---

## 11. 安全模型与设计红线

这节列出不能破的规矩。改任何跨边界代码（JS↔Rust、SQL、文件路径）前先读。

### 11.1 通用模型

- **project_root 钳制**：所有 import 解析结果必须落在 project root 内（`ensure_within`）。
- **目录穿越防护**：路由路径里的 `..`/`.`/`\`/NUL/空段 → 404。静态兜底（`resolve_static`）
  在此之上先逐段 percent-decode 再校验：解码出 `/`（`%2F` 走私）、`.`、`..`、`\`、NUL、
  空段同样 404。
- **超时熔断**：`server.timeout` + `v8::IsolateHandle::terminate_execution`（408）。
- **SQL 注入**：`db.query/exec` 全部参数化；`db.table().select().where()` 构造器走标识符
  白名单 + 参数化值（sea-query）。见 §4 红线。
- **manifest 强校验**：`manifest.yaml` 的 `name` 必须等于父目录名，防止模块名与路由脱节。
- **租户跳转腿豁免**：`tenant.anonymous_paths` 与 auth 匿名列表同为「去 base 前缀 + 通配」，
  命中路径免 "缺租户头 400"（OIDC 302 浏览器跳转带不了自定义头）；已带的头仍照常注入。
  通配四形态（v0.1.20，两处实现同一语义）：字面 / 尾 `/*` 严格一层 / 中段 `*` 恰好一段 /
  `**` 跨任意段（`tenant.anonymous_paths: ["/public/**"]`）。

### 11.2 证书驱动的 GET 限制（运行时校验）

基于非对称加密（RSA-2048 + RS256 JWS）的证书校验**强制开启、不可绕过**：未配齐两个
证书路径即启动报错退出。没有任何 config/CLI 开关可跳过（防止误跑无证书校验的实例）。

- **有效期内**：正常服务（`certificate_status = valid`）。
- **宽限期内（默认 30 天，可配 `grace_days`）**：所有 **GET** 请求返回 `403`，标准信封；
  其余方法正常。
- **宽限期结束后**：启动期 `from_config` 检测即 `ERROR` 并中止进程（`process::exit`）；
  运行中（热替换成过期证书）则 GET 持续 `403`（服务不中断，运维可替换证书恢复）。
- **热加载**：`notify` 监听公钥/证书文件变更（事件驱动，不轮询 mtime），原子更新
  `AppState` 内共享状态（`Arc<RwLock>`），重载失败保留旧状态。

```yaml
server:
  public_key_path: "./config/public_key.pem"   # SPKI PEM 公钥（仅验签，私钥不落服务器；必配）
  certificate_path: "./config/certificate.jws" # JWS：Base64URL(Header).Payload.Signature；必配
  grace_days: 30                               # 默认 30；缩窄可加速告警
```

生成与续期（`tools/oj-cert`；格式契约单一事实来源在 `oj-cert`，CLI 与 `cert` 全局同源；
验签与状态判定在 `serve/src/certificate.rs`）：

```sh
cargo run -p oj-cert -- gen -o config --days 365   # 生成 private.pem / public.pem / cert.jws
cargo run -p oj-cert -- renew -k config/private.pem --days 365   # 用现有私钥重签续期
```

- Header `{"alg":"RS256","typ":"JWT"}`（拒绝 alg=none 降级）；Payload `{nbf, exp}`（Unix 秒）；
  Signature 为 RSASSA-PKCS1-v1_5(SHA256)。私钥**仅签发端保管**，服务器只放公钥 + 证书。
- CLI `--cert-path` / `--key-path` 仅覆盖路径、不豁免校验。
- 监控：`GET {base}/health` 返回证书状态（宽限/过期仍可访问，便于探测）。

（设计背景见 `docs/superpowers/specs/2026-08-26-certificate-design.md`。）

### 11.3 桥层设计红线（不要破）

- 动态标识符（表/列）**只**来自 `SchemaRegistry`，绝不来自 JS 字符串；值**只**通过绑定参数
  传递，不拼接 SQL。
- `JsRuntime` 是 `!Send`：池与持有它的 event loop 同线程（current_thread）；inspector/WS 用
  `spawn_local`。
- `panic = "unwind"` 必须在所有插件 profile 中保持。`oj_plugin_entry!` 依赖 `catch_unwind`
  收敛跨边界 panic（任何下游 profile 不得覆盖为 abort）。
- `bootstrap.js` 必须保持 7-bit ASCII。lazy ESM 的 impl 门面（sql_parse_impl/blob_chunks_impl/node shim 骨架）同受编译期 ASCII 门禁——`ascii_str_include!` 非 ASCII 直接 compile fail；仅 vendored 大文件（`Computed` 形态）由 `mod_tests` 的 7-bit 守卫兜底。
- 失败的 runtime **不回池**（drop 而非 checkin），避免复用可能损坏的 isolate。
- `StableState` 首次共享后不可变；命名实例/注册表/插件能力须在**构造期**注入。

---

## 12. 测试

给 oj 自身写测试时读这节（业务侧的两层测试见 [testing.md](testing.md)）。

### 约定

- **Rust 单元测试**就近放各模块 `#[cfg(test)]`；`cargo test --release --workspace` 跑全部
  （根 crate 单测 + oj/tests/e2e.rs 端到端 + 各插件测试）。测试数量随开发增长，勿在任何
  文档/断言里写死。
- handler 级验证：注入 `InMemoryAccessor` / `InMemoryKV`，断言 `Capture.body` 的 JSON，
  复用 `Bridge::new(...).run_with(...)`。
- **业务 API 测试**（`*.test.ts`）用 `oj test` 进程内运行器（真实运行时 + 真实路由管线，
  零 TCP），另可配 vitest 纯 mock 层。见 [testing.md](testing.md)。
- **勿用 `deno test`**：`json`/`db`/`http` 等全局只存在于本 bridge。
- 异步测试用 `tokio::test(flavor = "current_thread")`。`JsRuntime` 是 `!Send` 的，且池
  运行在 current_thread 运行时上（`src/bridge/runtime.rs`）。
- **TDD red-first**：先写失败测试 → 确认失败 → 最小实现 → 确认通过 → commit。

### 结构

- `oj/tests/e2e.rs`：端到端验收（UC-1…15）。`start()` 返回 2 元组 `(SocketAddr, JoinHandle)`；
  测试用 `cfg.server.port = 0` + `db default = "sqlite::memory:"` 隔离；每个用例都要自带
  `manifest.yaml`（缺失会启动失败）。负向路径覆盖：404（无路由/穿越）、405（方法未导出）、
  500（编译错误）、408（死循环超时后 server 存活）、build→release 全链路。
  `E2E_LOCK` 串行锁避免端口/文件冲突。
- 单元测试随模块内联（`#[cfg(test)]`）；独立优先：内存后端（`InMemoryAccessor` /
  `InMemoryKV` / `SqlxAccessor::arc("sqlite::memory:")`）、临时目录、`httptest` 桩 ES/fetch、
  本地 `TcpListener` 桩，全程不依赖外部服务。
- 插件适配器测试（`bridge::ffi::adapter_tests`）：mock vtable（Rust 函数指针 + 预置
  FfiFuture）验证 FfiXxxBackend 转发 + Drop close + 返回编码解码。共享静态用 `T_LOCK`
  串行化并在测试开头清理（避免跨测试污染，见 bus `DELIVER_TARGETS` 经验）。
- 真服务集成测试 + 环境变量门控（**在插件 crate 内**，本地无服务时默认跳过）。env 门控矩阵：
  - `OJ_TEST_PG=postgres://…` → `oj-db-postgres`（vtable roundtrip）
  - `OJ_TEST_MYSQL=mysql://…` → `oj-db-mysql`（vtable roundtrip）
  - `OJ_TEST_REDIS=redis://127.0.0.1:6379/1` → `oj-kv-redis`（vtable roundtrip）
  - `OJ_TEST_S3=endpoint|bucket|region|access|secret|path_style` → `oj-blob-s3`
  - `OJ_TEST_KAFKA_BROKERS=b1:9092,b2:9092` → `oj-bus-kafka`
  - `OJ_TEST_RABBITMQ_URL=amqp://…` → `oj-bus-rabbitmq`
  - **离线、无需 env**：`oj-es`（httptest 内存 mock 覆盖 vtable/HTTP 全路径）、
    `oj-auth`（纯 JWT/Guard 单测）、`oj-mail`（本地 file transport 落盘 `.eml`）。
  - 运行：`cargo test --release --workspace`（env-gated 测试未设 env 即内联跳过；
    `infinite_loop` 曾在部分平台 SIGSEGV，CI 现按平台开关 `skip_infinite_loop` 控制，
    默认跑全量，见 `.github/workflows/plugin-matrix.yml` 的 `select` job 注释）。

覆盖率经 `cargo llvm-cov --workspace --summary-only` 观测（目标行/区域 >90%）；完整测量与
提升套路见 [§12.1](#121-覆盖率测量与提升cargo-llvm-cov-实操)。

### 12.1 覆盖率测量与提升（cargo-llvm-cov 实操）

要看/要提覆盖率时按这节的操作手册走。

目标：**release 模式下行/区域覆盖率 > 90%**（debug 构建不在支持范围，且 dev 构建曾占
120G+ 磁盘，禁止）。测量用 `cargo-llvm-cov`，按 workspace 整体与按插件拆分两路。

#### 测量前必做：清理旧的 cov target

`cargo llvm-cov --workspace` 会把所有 30+ 目标的插桩产物写到 `target/llvm-cov-target`。
若该目录存在陈旧指纹或坏 `*.profdata`（magic 不符），整轮会随机 ENOENT（"could not
execute process … (never executed)" / os error 2），表现为若干目标编译失败而非覆盖缺口。
**每次测量前先清**：

```bash
rm -rf target/llvm-cov-target
```

#### 真服务 env 门控矩阵（仅在插件 crate 内生效）

未设 env 时对应测试内联 `skip`（仍算 passing），故无服务也能跑全量；设了 env 才连真库。
矩阵与 §12 一致：

| env 变量 | 格式 | 命中插件 | 是否离线 |
| --- | --- | --- | --- |
| `OJ_TEST_PG` | `postgres://…` | `oj-db-postgres` | 需真 PG |
| `OJ_TEST_MYSQL` | `mysql://…` | `oj-db-mysql` | 需真 MySQL |
| `OJ_TEST_REDIS` | `redis://127.0.0.1:6379/1` | `oj-kv-redis` | 需真 Redis |
| `OJ_TEST_S3` | `endpoint\|bucket\|region\|access\|secret\|path_style` | `oj-blob-s3` | 需真 S3/MinIO |
| `OJ_TEST_KAFKA_BROKERS` | `b1:9092,b2:9092` | `oj-bus-kafka` | 需真 Kafka |
| `OJ_TEST_RABBITMQ_URL` | `amqp://…` | `oj-bus-rabbitmq` | 需真 RabbitMQ |
| — | — | `oj-es`（httptest 内存 mock） | **离线** |
| — | — | `oj-auth`（纯 JWT/Guard 单测） | **离线** |
| — | — | `oj-mail`（本地 file transport 落盘 `.eml`） | **离线** |

> 注意：`oj-es` 不需要 `OJ_TEST_ES`。其覆盖靠 `httptest` 进程内 mock ES HTTP 服务走通
> vtable/HTTP 全路径，无需外部 9200。

#### 一键可复现测量命令

先起好真服务（见下方 `container` 起法），再：

```bash
rm -rf target/llvm-cov-target
OJ_TEST_PG='postgres://poc:poc@127.0.0.1:5499/oj_test' \
OJ_TEST_MYSQL='mysql://root:ojtest@127.0.0.1:3306/oj_test' \
OJ_TEST_REDIS='redis://127.0.0.1:6379/1' \
OJ_TEST_RABBITMQ_URL='amqp://127.0.0.1:5672/%2f' \
OJ_TEST_KAFKA_BROKERS='127.0.0.1:9092' \
OJ_TEST_S3='http://127.0.0.1:9000|oj-test|us-east-1|minioadmin|minioadmin|true' \
cargo llvm-cov --release --workspace --no-fail-fast --lcov --output-path cov-workspace.lcov
```

- `--release`：强制插桩 release（disk 约束）。
- `--no-fail-fast`：个别 env 缺服务时只跳过该插件测试，不让整轮中断。
- `--lcov`：输出 lcov 便于 lcov 工具/CI 聚合；不要的业务也可改 `--summary-only` 只看比例。
- 产物 `cov-workspace.lcov` 为本仓未跟踪文件，按需删；行/区域数来自该文件 `SF:`/`LF:`/`LH:`。

#### 真服务起法（macOS `container` CLI）

本机用 Apple `container` CLI（非 colima/docker）。它没有 `pull` 子命令，`container run`
会自动拉取。用法：`run -d --name <id> -p host:container -e KEY=VAL <image>`；进容器
`container exec <id> <args>`。

- **PostgreSQL**：`container run -d --name poc-pg -p 5499:5432 -e POSTGRES_USER=poc -e POSTGRES_PASSWORD=poc -e POSTGRES_DB=oj_test postgres:16`，env 用 5499 端口。
- **MySQL**：`container run -d --name poc-mysql -p 3306:3306 -e MYSQL_ROOT_PASSWORD=ojtest -e MYSQL_DATABASE=oj_test mysql:8`。
- **Redis**：`container run -d --name poc-redis -p 6379:6379 redis:7`。
- **MinIO（S3）**：`container run -d --name poc-minio -p 9000:9000 -p 9001:9001 minio/minio server /data --console-address ":9001`；**建桶必须用 `mc alias`**，否则 `mc mb /oj-test` 只会在容器根 fs 建目录而非 MinIO 桶：
  ```bash
  container exec poc-minio sh -c 'mc alias set oj http://127.0.0.1:9000 minioadmin minioadmin && mc mb oj/oj-test --region us-east-1'
  ```
  默认凭据 `minioadmin/minioadmin`；`path_style=true`（见上 env 段）。`real_s3_roundtrip_via_vtable` 用错桶会报 `NoSuchBucket`。
- **RabbitMQ**：`container run -d --name poc-rabbitmq -p 5672:5672 -p 15672:15672 rabbitmq:4-management`。**4.x 队列规则变更**：非持久 + 非排他 + 非自动删除的瞬时队列被拒（`INTERNAL_ERROR - Feature transient_nonexcl_queues is deprecated`）。测试 `queue_declare` 须 `durable=true; auto_delete=true`（见 `plugins/oj-bus-rabbitmq/src/lib.rs`）。
- **Kafka**：`bitnami/kafka` 已下架（404）。改用 `docker.io/redpandadata/redpanda:latest`（Kafka-API 兼容、单节点最简）或 `docker.io/apache/kafka:3.9.0`：
  ```bash
  container run -d --name poc-kafka -p 9092:9092 redpandadata/redpanda:latest \
    redpanda start --smp 1 --overprovisioned --kafka-addr 0.0.0.0:9092 --advertise-kafka-addr 127.0.0.1:9092
  ```
  env 用 `OJ_TEST_KAFKA_BROKERS='127.0.0.1:9092'`。
- **ES**：`oj-es` 离线不需要；若真要 `poc-es`，`container run -d --name poc-es -p 9200:9200 elasticsearch:8.x`（环境变量 `discovery.type=single-node`）。

#### 按插件拆分测量（定位缺口）

全 workspace 跑耗时且 env 门控下只看得到聚合数。定位单个插件缺口用：

```bash
OJ_TEST_PG='postgres://poc:poc@127.0.0.1:5499/oj_test' \
cargo llvm-cov --release --package oj-db-postgres --no-fail-fast --lcov --output-path cov-pg.lcov
```

首跑偶有 ENOENT（插桩二进制未缓存），重跑一次即过。

#### 提升套路（实测有效）

1. **离线插件优先**：`oj-es`/`oj-auth`/`oj-mail` 不依赖外部服务，先把它们的 vtable/分支/
   错误路径单测写满（mock vtable、`httptest`、`InMemoryAccessor`/`InMemoryKV`、本地
   `TcpListener` 桩、file transport 落盘比对）。离线路径能覆盖绝大部分行。
2. **env 门控真服务测试**：对 `oj-db-*`/`oj-kv-redis`/`oj-blob-s3`/`oj-bus-*`，写
   `env::var("OJ_TEST_*")` 读取 + 命中则 roundtrip、未命中则 `return` 的集成测试，覆盖
   真 vtable 收发 + ack/commit 路径。`oj-bus-kafka`/`oj-bus-rabbitmq` 还需补离线坏参测试
   （如 `bad value_b64`）覆盖错误分支。
3. **看 lcov 找缺口**：`grep -E '^DA:' cov-*.lcov` 中 `DA:<line>,0` 即未覆盖行，定向补测。
4. **穿透覆盖**：对 `RResult`（`oj-plugin-ffi`）用 `std::result::Result::from(r).is_ok()`
   判断，不要 `match RResult::Ok`（关联函数不可作模式）；`catch_unwind` 路径用故意 panic 的
   mock vtable 触发。

#### 测量后必做：清 disk

插桩产物极大（`target/llvm-cov-target` 可达 6G+，`target/debug` 可达 1.7G+）。跑完即清，
避免磁盘写满：

```bash
rm -rf target/llvm-cov-target target/debug
```

#### 结果登记

本仓曾达 **workspace 94.2%**（36,102/38,339 行），10 个插件均 ≥ 90%（最低 kafka/rabbitmq
90.9%；`oj-plugin-ffi` 在 workspace 跑中 88.9%；`tools/xtask` 58.5% 不在覆盖目标内）。
每次版本更新若改动这些模块，重跑上述命令核对比例是否回落 90% 以下，回落则补测。

---

## 13. 插件系统（cdylib + FFI）

要加后端、写第三方插件、或排查插件加载失败时读这节。

**分层**：开发侧按轴解耦（各后端轴各自 trait + 注册表），运行侧动态链接库可配置
装配。全部 FFI 跨界类型收在 `oj-plugin-ffi`；`src/bridge/ffi.rs` 收敛全部 unsafe
（`load_forget` dlopen + `Box::leak` 进程期存活，任何路径不 dlclose；插件必须 panic=unwind
profile）。适配器层 `FfiXxxBackend` 把插件 vtable 包装成 core trait 供 op 消费（构造放
core，装配层只经安全入口）。

**契约**（`oj-plugin-ffi`）：`ABI_VERSION`（当前 12，**严格相等**门禁）、`PluginDescriptor
{name, semver, abi_version, fingerprint, desc}`、各轴 repr(C) vtable（es/db/blob/bus/kv/auth）、
`HostContext`（log + deliver 回调）。`oj_plugin_entry!(init, kv => &VT)` 生成
`oj_plugin_abi_version()`、`oj_plugin_init()` 与每轴一个 `oj_plugin_axis_<name>` 符号
（paste 已 re-export 进 oj-plugin-ffi，插件无需自加依赖），并内建 `catch_unwind`。

**装配语义**（`plugin_loader.rs`）：

- 路径五级解析（先到先得）：`OJ_PLUGINS_DIR` > config `plugins_dir` > 打包布局
  （`OJ_BUNDLED_LD` 上溯两级得 `<bin>/plugins`，仅打包形态）> `<exe>/plugins`
  （bin/oj 旁即 bin/plugins）> `<workspace_root>/bin/plugins`（与 xtask 产物归置同形），
  相对路径相对 config 目录，最终目录 = `<plugins_dir>/<host-triple>/`。
  `host-triple` 由 `ffi::triple()` 运行时按 `std::env::consts` 重建（与 xtask `rustc -vV` 的
  host 一致）。这条链路不依赖 `build.rs`（根 crate 的 build.rs 只生成扩展 JS 内嵌表，
  与插件路径无关）。
- 双模式（`plugins:` 一段三用）：非空 map = 严格清单，只装配键列出的插件（缺文件/身份不符/
  `@semver` pin 不符 fail fast），值为插件 cfg（非空对象原样透传，空对象 = 回落轴适配器）。
  缺省/空 map → 扫描目录全部加载（目录不存在/为空 = 零插件，仅内置后端）。旧 list 写法
  `plugins: [a, b]` 废弃（解析报错）。
- 注册：abi 门禁（严格相等）→ `init` → **轴清单自报优先**（`oj_plugin_axes()` 返回
  `AxisDecl` 名+kind+vtable；TYPED 填 9 槽之一 es/db/blob/bus/kv/auth/mq/mail/ldap，
  GENERIC 进泛型轴注册表，v0.1.54）→ 清单符号缺失才回落逐轴
  `dlsym("oj_plugin_axis_<axis>")`（deprecated 告警；缺符号 = 不提供该轴）。加类型化轴
  零破坏（既有轴 vtable 形状变更才 bump ABI）；泛型轴零宿主改动，JS 调用面
  `axis("name").op(...)`。
- 门禁：`ABI_VERSION` 严格相等唯一硬门禁；指纹不符仅告警。`op_plugins` / JS `plugins()` /
  公共端点 `GET {base}/plugins` 输出插件名/semver/ABI/指纹/**自描述 desc** + 宿主
  ABI_VERSION（升级核对窗口）；db 轴插件另有 `caps`（`{dialect, capabilities[]}`，与插件
  `describe()` 同词汇）。
- 清单锁（v0.1.88）：`cargo xtask build` 末尾写 `bin/plugins/<triple>/plugins.lock.json`
  （`[{name, abi, fingerprint}]`）。扫描装配时，目录里出现锁未登记的库文件 → **拒载并点名**
  （增量覆盖残留旧插件的典型症状）；锁内条目在目录中缺失、或 abi/fingerprint 与实物不符 →
  stderr 告警（整体拷贝不完整的信号）。`cargo xtask plugin <name>` 只拷单库、**不刷新锁**。

**各轴接线**（serve_cmd `build_registries`）：

- es 键选单后端；「cfg es 声明但无 es 插件」→ fail fast。
- db 认领式注册表：内置 sqlite/memory 打底 + 插件 db 工厂（scheme 交集冲突 fail fast；
  未知 scheme 明确报错）。
- blob 键选单 vtable 槽：多 blob 插件冲突 fail fast；driver != local 且无插件 → fail fast。
- bus 键选注册表：内置 local + 插件 kafka/rabbitmq（kind 冲突 fail fast；声明 kind 但无
  插件 → "unknown broker kind"）。FFI broker 经全局 `DELIVER_TARGETS` 按 topic 扇出。
- kv 键选单 vtable 槽：redis.default 声明 → 经 oj-kv-redis connect（探活 fail-fast）；
  未声明 → InMemoryKV 内置兜底。

**升级回滚**（部署侧）：插件替换用 `.new`/`.bak` 原子换名；`cargo xtask plugin --check`
预检；ABI bump 部署顺序 = 先升插件到新 ABI 并验证，再升宿主（或同版本原子升级）。
平台矩阵与 `bin/plugins/<triple>/` 布局见 `.github/workflows/plugin-matrix.yml`。

**第三方插件**：见 [plugins/plugin-development.md](plugins/plugin-development.md)（FFI 契约、ABI 纪律、
入口宏、panic 归因）。

---

## 14. 设计权衡与已知约束

为什么长这样、什么还没做，记在这节。提新需求前先查「仍开放」清单。

### 已定裁决

见 spec `docs/superpowers/specs/2026-08-22-oj-server-sample-design.md` §8 的 D1–D4：

- 相对 `require("./x")` 自 v0.1.30 起可用（候选 .js/.json/index.js、JSON 模块、循环 require 返回部分 exports；见上文 CJS 互操作一节）。
  外部后端已于插件系统阶段全部 cdylib 化（见 §13）。
- `build` 已实现（按模块版本目录 + 产物保留原名原结构 + 默认 minify + manifests.yaml 锁 +
  确定性 tgz + release 聚合），设计见
  `docs/superpowers/specs/2026-08-23-oj-build-design.md`。

### 已落地（旧待办销账）

HTTP 服务（`serve/` + `oj`）；`db.tx(fn)` 回调式事务；执行看门狗（`KillSwitch` 跨线程
`terminate_execution` 超时熔断，超时回 408 信封）；handler TS 类型（`sample/global.d.ts`）。

### 仍开放

- **fetch SSRF 防护**：出网白名单、内网/RFC1918/链路本地 IP 阻断、body 上限、
  DNS 解析后复检（防重绑定）、重定向复检。目前均未做（`fetch` 由 deno_fetch 扩展
  提供 WHATWG 语义，桥内无独立 fetch.rs；仅 `no_proxy` 注入）。
- ~~**V8 内存上限**~~：**已落地（v0.1.40）**——`server.js_heap_limit_bytes`（默认 256 MiB，
  ≥32 MiB）经 V8 near-heap-limit 回调终止超限 isolate 并丢弃（不回池），超限请求 5xx 信封。
  已知边界：单个 > 限额的巨型分配仍可能触发 V8 Fatal（V8 二次逼近语义），文档登记。
- **op 边界埋点**：`metrics` + `/metrics` 端点（exec 时长、op 计数/延迟、db 延迟、v8 堆）。
- **错误信息收敛**：`json.fail` 与 500 路径不泄露 Rust/DB 内部细节的审计。

---

## 15. 排错

框架层报错先来这张表查。业务侧错误码另见 user-manual §10。

| 现象 | 原因 / 处理 |
|---|---|
| debug 构建失败（rusty_v8 链接错误） | 本仓库禁止 debug 构建；一律 `--release`（见 §1）。 |
| `Extension code must be 7-bit ASCII` | `bootstrap.js` 含非 ASCII。改为英文。 |
| `Cannot create a handle without a HandleScope`（进程退出时） | 创建了未轮询 event loop 的空闲 JsRuntime 并 drop。RuntimePool 按需增长已规避；不要手写预热。 |
| `unknown table 'x'` / `unknown column 'y'` | 标识符不在 `SchemaRegistry`。先在构造期 `registry.table(...)` 声明。 |
| handler 无响应 / 永远 pending | 未调用 `json.ok/fail/finish`；或 `.catch` 缺失导致 Promise rejection 未被捕获。死循环会被 KillSwitch 超时熔断（408）。 |
| `fetch` 回环慢（ms 级） | 系统代理拦截。client 已 `no_proxy`；确认未另建带代理的 `reqwest::Client`。 |
| inspector 连不上 | 须构造传 `inspect=true` **且** `await start_inspector(&b, addr)`。 |
| 插件拒载（ABI / 身份 / semver） | `ABI_VERSION` 严格相等门禁；`cargo xtask plugin <name> --check` 预检定位。 |
| 某轴报 "not configured" / 找不到后端 | 该轴无插件提供（缺符号 = 不提供该轴），或 `plugins:` 清单未列。 |
| 启动报 `missing manifest.yaml` / manifest name 不符 | 首层子目录缺清单，或 `name` ≠ 目录名。补齐 / 对齐。 |
| 启动报 `manifests.yaml … run oj build first` | release 锁缺失/损坏/指向不存在版本。跑 `oj build`。 |
| 启动报 `certificate …` 系列错误 | 缺路径/密钥不匹配/JWS 格式错/宽限尽。见 §11.2；`oj-cert` 重签。 |
| 启动报 `redis 'default': …` | Redis 不可达（fail-fast）。起 Redis 或核对 URL；不依赖就注释掉 `redis:` 段。 |
| 400 `missing tenant header` | `tenant.enable` 且未带租户头。客户端补 header。 |
| 401 `missing or invalid bearer token` | auth 启用且路径不匿名。走登录端点换 token。 |
| 500 `transaction already active` | 嵌套 `db.tx`。合并为一个事务回调。 |
| 日志 `open transaction … rolled back at request end` | `db.tx` 漏 await。修 handler；数据已按未提交丢弃。 |
| `bus.publish` 收不到广播 | bus 缺省为进程内，跨实例不互通。发布与订阅须同实例。 |
| `GET {base}/…/ws` 404 | release 未重新 build，或 URL 含版本段。先 `oj build`。 |
| 改 `api.ts` 不生效 | release 下 dist 未更新 / 换版本未重启。同步 dist；必要时重启。 |
| `blob not configured` / `es not configured` | config 无对应段。加 `blob:` / `es.endpoint`。 |
| 启动报 M004 / 迁移账本落后 | release verify 门禁：有迁移未应用。先 `oj migrate` 再启动。 |
| 启动报 `ext_boot: …` 并拒启 | ext_boot.js 语法错/导入失败/顶层 await 抛错。看报错定位；改完重启。 |
| 改了 `ext_boot.js` 没生效 | 不做热重载，装配期已冻结 spec。重启进程。 |

完整运维排障表见 [ops-manual.md](ops-manual.md) §7。

---

## 16. 提交与 CI

提交代码前读这节：门禁是什么、CI 怎么跑、怎么只跑一条平台腿。

- 门禁：`cargo fmt --check` + `cargo clippy --release --all-targets -- -D warnings` +
  `cargo test --release --workspace`（+ sample 的 TS 类型门禁 `cd sample/unit && npm run typecheck`
  （`tsc -p ../tsconfig.json`，校验 `src/` + `unit/` 与 `global.d.ts` 运行时不漂移，见
  `plugin-matrix.yml`）+ L1 `oj test` 与 L2 vitest，见 `sample-tests` job）。`infinite_loop` 曾全局
  `--skip`，现已改为按平台开关，默认跑全量。
- 纪律：改动后 **release 下测试与构建都要绿**才算完成；**TDD red-first**（先失败测试再
  最小实现）；commit 尾随 `unix@vip.qq.com ai`。
- CI（`.github/workflows/`）：`release.yml`（linux-gnu / macos / windows 三平台测试 + 打包）
  与 `plugin-matrix.yml`（宿主 + 全部插件矩阵，`cargo xtask` 同款布局）。全部 `--release`。
- **CI 资源策略**（v0.1.22 起，治「一个平台红 → 三平台陪跑」）：
  - `plugin-matrix.yml` 按平台派发：`platforms=windows` 只生成 Windows 那条腿（另两条的 runner
    不起），`shared_jobs=false` 再跳过 fmt+clippy 与 sample L1/L2 两个平台无关 job。修哪个平台
    就只验哪个平台；改共享代码时仍用默认 `platforms=all`（三平台是安全网，别长期只跑一条腿）。
  - concurrency（group = `ref` + 平台选择，`cancel-in-progress: true`）：同一意图的旧矩阵被新派发
    取代即取消；不同平台选择并存（互不误杀）。
  - 缓存：只缓 crate 源码/索引 + rusty_v8 预编译库。**不缓 `target/`**：本仓 release target 12G+，
    三平台相加超 GitHub 每仓 10G 上限，会被 LRU 互相挤出，命中率归零还倒赔上传时间。
  - `release.yml` 不提供按平台选择（发行物必须三平台齐全），单平台出错用 GitHub 的
    "Re-run failed jobs" 只重跑那条腿（缓存使其热启动）。
  - 各 job 均设 `timeout-minutes`：挂死不再默认烧满 360 分钟。
- 精确 pin `deno_core` 版本（V8 ABI 随其变化）。
- 产物统一 `cargo xtask build` 归置 `bin/`，发行布局与插件发现路径同形。
