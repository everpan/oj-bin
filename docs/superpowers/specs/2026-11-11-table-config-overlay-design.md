# 表配置管理（`--config` DSN + `_system/config` CRUD + 父子进程热换代）设计

日期：2026-12-13（基于 2026-11-11 初稿重设计，经两轮五方专家评审修订；历史见附录 A/B）
状态：待评审

## 1. 意图与背景

旧稿以「`config.yaml` 为底 + `_oj_config` 表做局部覆盖 + sample admin handler 写表」为核心，
存在三个结构性问题：

1. 配置真源仍是文件，表只是补丁；远程运维仍依赖 YAML 基线。
2. 写表逻辑散在 sample 业务模块，core 的 `_system/config` 只能读摘要和手动 POST 触发。
3. 进程内热更复用 `StableState`（冻结 `vars`/连接池/插件单例），大量配置段只能标
   `restart_pending`，无法做到真正的全量热更新。

本次重设计将配置管理收敛为：

1. **`--config` 双形态**：传 YAML 文件按原先方式运行；传 DSN 串则直接以该库中的
   `_oj_config` 表为配置真源（表不存在则自动建表，并从默认 `config.yaml` 校验后导入）。
2. **内置 CRUD 与暂存/生效分离**：`oj serve` 的 `{base}/_system/config` 直接提供查、改、删、
   预检与热更；写操作要求 `superadmin` 角色，全部写表由 supervisor 在全局锁内执行，
   全部 worker 就绪后才提交生效值，失败可回滚，不污染真源。
3. **nginx 式父子进程热换代与多 worker 并发**：`oj serve` 统一以「轻量 master 监督者 +
   N 个 worker」运行（含 Linux/macOS/Windows 零丢连接监听交接）。所有 worker 共享同一监听
   socket 并发 accept；配置变更逐槽滚动替换，全配置段随新进程生效。

## 2. 裁决汇总

| # | 裁决 | 来源 |
|---|------|------|
| 1 | `--config` 为 YAML 文件 → 按原先方式（文件为真源）；为 DSN 串 → 以该库 `_oj_config` 表作为启动配置真源 | 用户 |
| 2 | DSN 模式下表不存在 → 自动初始化建表，并从默认搜索路径的 `config.yaml` **先校验、后导入**（找不到则用内置默认值）；导入剔除 `platform/fs/secrets/plugins_dir/mounts` 本机段 | 用户 + 评审修订 |
| 3 | 通过 `{base}/_system/config` 直接 CRUD 配置并保持全量热更新 | 用户 |
| 4 | `GET _system/config` 保持放开（任意已认证非匿名用户；无 auth 时仅回环），敏感值三层脱敏，且**脱敏占位符回写自动还原原值** | 用户 + 产品评审 |
| 5 | `POST` / `PUT` / `DELETE` 要求 `superadmin` 角色（无 auth 配置时允许回环引导）；**POST 收紧属破坏性变更**，写入升级说明 | 用户 + 产品评审 |
| 6 | `--config` DSN 以 `--config` 特殊实例保持，专为配置使用（实现为 core 内部经 `DbBackendRegistry` 建立的池化 `DataAccessor`，v1 不向 JS 开放绕权写入口） | 用户 + 工程评审 |
| 7 | 全量热更新通过父子进程热启动子进程实现；YAML 与 DSN 模式**统一**采用该进程形态（`OJ_SUPERVISOR=off` 回退开关仅限 YAML 模式） | 用户 + 评审修订 |
| 8 | **Windows 与 Unix 同等实现零丢连接监听交接**（逐 worker 命名管道 `WSADuplicateSocketW` + 命名停止事件） | 用户 |
| 9 | **参考 nginx master/worker 模型支持多 worker 并发**：`server.worker_processes`（默认 `1`，`0` = 按 CPU 核数自动）；所有 worker 共享监听 socket；逐槽滚动换代（最多 1 个旧槽排空，峰值进程 N+1）；站点定时任务与启动迁移/seed 固定在 0 号 Leader | 用户 + 工程裁决 |
| 10 | `_system/config` 留在 worker；supervisor 零插件、不 accept、不反代业务流量；**所有 DB 写操作由 supervisor 先抢全局锁后执行**，worker 仅做静态预检并上送候选补丁 | 两轮评审共识 |
| 11 | 配置表区分 `value_json`（生效）与 `pending_json`（暂存）；**全部目标槽位 `Ready` 后才事务提交**并向调用方返回 `200 OK`；`GET`/`health` 经 IPC 读取 supervisor 权威视图 | 两轮评审共识 |
| 12 | 读表/建表走 db 轴 `DataAccessor`（`_oj_sequences` 先例），不在 core 直连 sqlx；私钥不出部署机 | 沿用初稿评审勘误 |

## 3. `--config` 双形态与启动流程

### 3.1 形态判定（按序匹配，避免误判）

在 `load_cfg` / `resolve_config_source` 入口统一判定：

1. **已存在的常规文件**（无论扩展名）→ **YAML 文件模式**。
2. 以 `.yaml` / `.yml` 结尾但文件不存在 → 报「配置文件不存在」，不当作 DSN。
3. 命中已注册 `DbBackend.schemes()` 前缀 → **DSN 表配置模式**（覆盖 `mysql://`、
   `postgres://` / `postgresql://`、`sqlite://`、`sqlite::memory:`、`jdbc:dm://` 等，不做裸
   `scheme://` 字符串猜测）。
4. 其余 → 明确报错。

**v1 范围**：DSN 形式 `--config` 先仅支持 `oj serve`（及 `oj config init/export` 辅助命令）；
`oj test/migrate/exec/openapi/mcp/build` 收到 DSN `-c` 时明确 fail-fast 提示暂不支持。

**`config_dir` 锚定（确定性，不随首启文件漂移）**：
- YAML 模式：取配置文件父目录。
- DSN 模式：严格按 **`--config-dir` > `OJ_CONFIG_DIR` > 进程 CWD** 解析（不依赖首启是否
  碰巧存在导入用 `config.yaml`）；文档建议 DSN 部署对本机私钥/静态目录/sqlite 一律用绝对路径。

**展示字段**：`GET _system/config` 与 `/health` 新增 `config_source`（YAML 为文件路径；
DSN 为复用 `secret::redact` 并补 query 口令打码后的脱敏 DSN）；保留 `config_path` 作为
同值废弃别名至少一个版本周期。

### 3.2 DSN 模式启动时序

```mermaid
sequenceDiagram
    participant SUP as Supervisor（父进程）
    participant PL as 插件加载器
    participant DA as 配置库 DataAccessor（core 内部池）
    participant DB as 配置库 (_oj_config)
    participant W0 as Worker #0（Leader）
    participant WN as Worker #1..N-1

    SUP->>SUP: 解析 --config DSN；定位本机 plugins_dir / secrets / config_dir；检查 RLIMIT_NOFILE
    SUP->>PL: 仅按 DSN scheme 预装对应单个 db 插件（不重复全量装配）
    SUP->>DA: 经 DbBackendRegistry 建立 --config 内部池化实例
    SUP->>DB: SELECT section, value_json, pending_json, ... FROM _oj_config
    alt 表不存在（精确匹配 1146 / 42S02 / 42P01 / no such table / DM -2106）
        SUP->>DB: CREATE TABLE IF NOT EXISTS _oj_config
        SUP->>SUP: 搜索默认 config.yaml → 剔除禁改段 → load_cfg_from_doc 预校验
        alt 校验通过
            SUP->>DB: 单事务写入生效行（updated_by='import'）
        else 无 config.yaml
            SUP->>DB: 写入空初始标记（reload_api 在 DSN 模式强制开启）
        end
    end
    SUP->>SUP: 读取生效值（pending_json 不参与启动）；绑定监听 socket（保持 FD_CLOEXEC）
    SUP->>W0: spawn：传监听句柄 + 控制管道 + doc + gen + worker_index=0
    W0->>W0: load_cfg → 装配插件 → 启动迁移门禁/seed（仅 0 号槽）→ 任务闭门 → Ready
    SUP->>WN: 依次 spawn（worker_index=1..N-1；跳过迁移/seed）
    WN-->>SUP: Ready
```

- **私钥与解密**：`secrets.private_key_path` / `OJ_SECRET_KEY*` 始终从本机环境读取；
  配置 doc 中的 `ENC[...]` 由 worker 在 `load_cfg` 内解密。supervisor 做静态结构预检时不
  落盘明文配置。
- **禁改段隔离**：`platform` / `fs` / `secrets` / `plugins_dir` / `mounts` 不进 `_oj_config`，
  始终由本机启动参数/环境提供。

### 3.3 `--config` 专用实例的边界（安全修订）

- core 内部持有 `--config` 的 `DataAccessor`（经 `DbBackendRegistry::connect(dsn, config_dir)`
  建立的池化句柄，随 worker 生命周期复用；现有 FFI vtable 仅接受 DSN 字符串，连接池上限
  沿用插件默认，不承诺无法透传的 `max_connections=1`）。
- **不受业务 `db_access.defaults` 的 `enforce: deny` / `read_only` 影响**，保证配置面自洽。
- **JS 侧默认不暴露可写 `DB("--config")`**：避免任意业务 handler 绕开 `superadmin` 与段白名单
  直写 `_oj_config`。`_oj_config` 沿用 `_oj_sequences` 先例走宿主裸 SQL，不污染全局
  `SchemaRegistry` 表名空间。

## 4. 配置表 `_oj_config`（生效 / 暂存分离）

```sql
CREATE TABLE IF NOT EXISTS _oj_config (
  section      TEXT PRIMARY KEY,       -- 顶层段名：server / vars / db / auth / plugins / …
  value_json   TEXT NOT NULL,          -- 当前生效的该段完整 JSON 值
  pending_json TEXT NULL,              -- 暂存值；SQL NULL = 无暂存；JSON 字面量 null = 暂存重置该段
  rollout_id   TEXT NOT NULL DEFAULT '', -- 当前暂存所属的换代事务 ID（CAS 防串改）
  updated_at   TEXT NOT NULL,          -- 最近生效时间（ISO8601 UTC）
  updated_by   TEXT NOT NULL DEFAULT ''
);
```

- MySQL 用 `section VARCHAR(128) PRIMARY KEY`，其余 `TEXT`（`pending_json` 可空）。
- **SELECT 优先建表**：仅当 `is_missing_table(err)` 精确命中方言「表不存在」特征
  （`data.vendor_code` 为数值 `1146` 或字符串 `"42S02"` / `"42P01"` / `"-2106"`，或 SQLite
  消息含 `"no such table"`；**绝不**用宽泛的 `category == "syntax"`）才执行
  `CREATE TABLE IF NOT EXISTS` 并重试一次。
- **语义**：
  - 运行期换代与崩溃自愈**只读 `value_json`**（最后可用配置）。
  - 所有 `PUT`/`DELETE`/`POST` 写操作**只能由 supervisor 在全局锁内写表**（见 §5.2）。
  - 滚动换代期间，新 worker 使用 supervisor 经 IPC 下发的**不可变候选快照**（绑定
    `rollout_id`）。**全部目标槽位 `Ready` 后**，supervisor 在单事务内按 `rollout_id`
    CAS 将暂存行提升为 `value_json` 并清空 `pending_json`。
  - 若滚动中某槽最终失败：已替换槽位回滚到旧 `value_json`，`value_json` 不变，保留
    `pending_json` 供排查，接口返回 500/504 与 `apply_status: "failed"`；支持
    `POST ?revert=1` 清空暂存回退到当前生效值。

## 5. `{base}/_system/config` CRUD 与热更契约

路由留在 **worker** 的 `serve/src/reload.rs` 外层 fallback，复用现有 `AuthGuard`、
`ConnectInfo`、TLS 与 `mounts` 前缀；supervisor 不承接 HTTP。

### 5.1 方法与鉴权矩阵

| 方法与路径 | 说明 | 鉴权 | YAML 文件模式 | DSN 表配置模式 |
|---|---|---|---|---|
| `GET {base}/_system/config` | 经 IPC 取 supervisor 权威代际/滚动状态 + 已提交 `effective`（脱敏）+ `sections` | 非匿名已认证用户；无 auth 仅回环 | 支持 | 支持 |
| `PUT {base}/_system/config` | 原子替换 body 指定 section：`{"sections": {"vars": {...}}, "base_sha256"?}`；默认校验+暂存+热更，`?apply=0` 仅暂存，`?wait=0` 异步返回 202 | `superadmin`（无 auth 仅回环） | `409` | 支持 |
| `DELETE {base}/_system/config` | 批量重置：`{"sections": ["vars"], "base_sha256"?}`；`auth`/`db`/`server` 需显式 `?confirm=reset-<section>` 才允许重置 | `superadmin` | `409` | 支持 |
| `POST {base}/_system/config` | 应用暂存并换代；互斥旗标（同给 >1 个回 400）：`?force=1` 强制换代、`?dry_run=1` 仅预检 diff、`?revert=1` 清空未提交暂存、`?rollback=1` 回滚到上一代快照；支持 `?wait=0` | `superadmin`（无 auth 仅回环） | 支持（读文件，`revert/rollback` 返回 409） | 支持 |

- **superadmin 判定**：调用 `AuthGuard::verify(path, method, authorization, Some(headers))`
  （传入完整 headers 以支持 cookie 会话 + CSRF 双提交）；要求返回 `Ok(Some(user))` 且
  `roles` 含 `"superadmin"`（`Ok(None)` 匿名命中一律拒绝）。
- **DSN 模式强制开启 `_system/config`**：忽略 `server.reload_api=false`；YAML 模式仍受
  `server.reload_api` 控制。
- **响应与错误体**：
  - `GET` 保持裸 JSON（向后兼容），代际/状态取自 supervisor（杜绝命中旧槽位时读到过期 sha）：
    ```jsonc
    {
      "generation": 4,                // 已提交代际，仅本 supervisor 内单调，跨副本不比大小
      "sha256": "…",                  // 已提交生效 doc sha（多副本收敛判据）
      "stored_sha256": "…",           // 含暂存的目标 doc sha
      "worker_generation": 4,         // 当前受理 GET 的 worker 自身运行代际
      "worker_sha256": "…",           // 当前 worker 本地运行 doc sha（滚动期可能短暂落后）
      "max_updated_at": "…",
      "pid": 12345,
      "worker_started_at": 1760000000,
      "config_source": "postgres://db.internal:5432/oj",
      "config_path": "postgres://db.internal:5432/oj", // deprecated 别名
      "config_mode": "dsn",
      "apply_status": "clean",        // "clean" | "staged" | "applying" | "degraded" | "failed"
      "pending_apply": false,
      "rollout_complete": true,
      "rollout_id": null,
      "leader_status": "ready",       // "ready" | "restarting" | "down"
      "last_apply_error": null,
      "workers": [ { "index": 0, "pid": 12345, "generation": 4, "status": "ready" } ],
      "effective": { /* 已提交生效 doc（脱敏） */ },
      "sections": { "vars": { "updated_at": "…", "updated_by": "…", "pending_action": "replace" } }
    }
    ```
  - 写操作成功统一 `{code:0, msg:"ok", data:{saved:true, applied:true, unchanged:false, generation:4, pending_apply:false, rollout_complete:true, target_sha256:"…"}}`；
    `?apply=0` 返回 `applied:false, pending_apply:true, rollout_complete:false`。
  - 同步等待超过 `server.rollout_timeout`（默认 60s）或指定 `?wait=0` → **202 Accepted**
    `{code:0, msg:"rollout in progress", data:{applied:false, rollout_complete:false, rollout_id:"…", target_sha256:"…"}}`，调用方轮询 `GET` 直至 `rollout_complete:true && sha256==target_sha256`。
  - 错误统一 `{code, msg, data}`：
    - `400`：`{"code":400,"msg":"invalid config","data":{"errors":[{"section":"auth","path":"auth.jwt_secret","reason":"must not be empty"}]}}`
    - `401`/`403`：`{"code":403,"msg":"superadmin role required","data":null}`
    - `409`（YAML 模式写）：`{"code":409,"msg":"config is file-backed; edit config.yaml and POST to reload","data":{"config_mode":"yaml"}}`
    - `409`（锁冲突 / `base_sha256` 不匹配）：`{"code":409,"msg":"reload in progress | config sha mismatch","data":null}`
    - `500`/`504`（换代失败）：`data` 附 `apply_status`、`last_apply_error`、失败槽位与预就绪 stderr 摘要。
    - `503`：`{"code":503,"msg":"config store unavailable","data":null}`。
- **并发与乐观锁**：supervisor 持有全局单状态机串行锁；`PUT`/`DELETE` 带 `base_sha256` 时
  由 supervisor 对 DB 已提交快照做 CAS 校验，不匹配返回 409。

### 5.2 写入安全与防自锁

1. worker 收到 `PUT`/`DELETE`/`POST` 后，**不直接写库**：仅在内存中生成候选目标 doc（合并
   暂存值 + 脱敏占位符还原，保持 `serde_yaml::Value` 标量类型），走 `load_cfg_from_doc`
   做快速静态预检，失败直接回 400。
2. 预检通过 → worker 经控制管道向 supervisor 发送 `Apply { patch, base_sha256, apply, wait }`。
3. **supervisor 先抢全局状态机锁**（若已有换代/暂存进行中且冲突，直接回 409，**零 DB 副作用**），
   再校验 `base_sha256`、写入带新 `rollout_id` 的 `pending_json`，并用该不可变快照驱动换代。
   - 若已有他人 `?apply=0` 的暂存段，无 `base_sha256` 的 `POST` 会在响应中列出将被一并提交的
     暂存清单（防多人暂存被误提交）。
4. 全部目标槽位 `Ready` 后提交 `value_json`（§6.3）；`jwt_secret` 轮换附
   `warnings: ["jwt_secret rotated: existing tokens/sessions invalidated"]`。

## 6. 统一父子进程监督者架构（nginx master/worker 模型）

参考 nginx：`master`（supervisor）负责绑定监听端口、管理 worker 生命周期与滚动换代；
`worker` 进程共享同一监听 socket 并发处理请求。与 nginx 的差异在于：oj 每个 worker 内部
本身就是一个多线程 V8 `RuntimePool`，因此进程级多 worker 是在 V8 池之上再加一层进程隔离
与多核横向扩展。

### 6.1 进程分工与控制管道

```mermaid
flowchart TD
    SUP["Master / Supervisor（父进程，轻量零插件）<br/>持有监听 socket · N 个 worker 槽位 · 全局写锁与滚动状态机<br/>不 accept、不加载 cdylib、不代理业务流量"]
    subgraph W0["Worker #0（任务 Leader，第 G 代）"]
        APP0["共享监听 FD accept + _system/config<br/>独占 crontab / TLA / 任务池 / 启动迁移与 seed"]
    end
    subgraph WN["Worker #1..N-1（HTTP Worker，第 G 代）"]
        APPN["共享同一监听 FD 各自 accept<br/>纯 HTTP / WS 处理，跳过迁移/seed 与 cron"]
    end
    subgraph ROLL["逐槽滚动换代（最多 1 个旧槽排空）"]
        NEWW["新槽位 Worker：继承同一监听 FD<br/>装配 App → Ready → 旧槽停任务/排空 → 全槽就绪后提交"]
    end
    SUP -->|spawn 并下发 doc + worker_index + gen| W0
    SUP -->|spawn 并下发 doc + worker_index + gen| WN
    W0 -->|"控制管道：Apply(patch) / QueryMeta"| SUP
    WN -->|"控制管道：Apply(patch) / QueryMeta / TasksProxy"| SUP
    SUP -->|"逐槽 spawn / 停旧任务 / OpenTasks / Commit / Drain"| ROLL
```

- **共享监听与并发**：N 个 worker 继承同一监听句柄各自 accept，由内核队列分发连接（无需
  `SO_REUSEPORT`）。水平触发 `epoll`/`kqueue` 在极高连接速率下有轻微惊群开销（败者
  `EAGAIN` 后睡眠，非忙转），Windows IOCP `AcceptEx` 由内核直接分发完成包；不手写边沿触发
  accept 循环，是否启用 `EPOLLEXCLUSIVE` 待压测后定。
- **控制管道**：每 worker 一条独立管道（Unix `socketpair` 经 `OJ_SUPERVISOR_FD` 传入，
  Windows 按 GUID 命名管道按名打开），长度前缀 JSON 帧：`Ready` / `Apply` / `TasksStopped` /
  `OpenTasks` / `Commit` / `Drain` / `QueryMeta` / `TasksProxy`。
- **任务管理面路由**：`{base}/tasks*`（list/stop/PATCH cron/logs）在非 0 号槽收到时，经
  控制管道转发给 0 号 Leader 执行，避免负载均衡打到空注册表导致「假停止」。
- **父死子随**：worker 监听控制管道 EOF（Linux 另加 `prctl(PR_SET_PDEATHSIG, SIGKILL)` 并在
  设置后立即复查 `getppid()`，消除 fork→prctl 竞态；Windows 加入
  `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` Job Object 并监视父进程句柄）。
- **supervisor 停机**：收到 SIGTERM/Ctrl+C 时先进入不就绪态（配合 K8s endpoints 摘除），
  拒绝新换代，**对所有 worker 并发发出排空信号并共享同一个全局 `drain_deadline`**（而非
  逐槽串行累加超时），到期强杀并回收；`--daemon` 在首代全部 worker `Ready` 后才写 ready
  管道（写端 `CLOEXEC` 且不传给 worker），worker spawn 一律剥离 `--daemon` 并带 `--worker`
  角色参数，Unix 统一走 `daemon_reexec_cmd()`。
- **PID 1 与僵尸回收**：Linux 下 supervisor 调 `prctl(PR_SET_CHILD_SUBREAPER)`（非 PID 1
  容器/守护场景同样生效）并以 `waitpid(-1, ..., WNOHANG)` 循环收割所有子进程与孤儿孙进程。

### 6.2 多 worker 并发模型与任务单点语义

- **配置项**：`server.worker_processes`（默认 `1`；`0` = `auto`，取
  `std::thread::available_parallelism()`）。supervisor 启动时检测容器 cgroup CPU limit 与
  `auto` 结果不一致时输出 WARN，建议容器内显式设值。
- **容量换算**：稳态 V8 runtime 总数 ≈ `N × server.pool_size`；单库连接池总数 ≈
  `N × 插件池上限`（sqlx 默认每池 10）；WS 上限 ≈ `N × ws.max_connections`。supervisor
  启动时检查/上调 `RLIMIT_NOFILE`（不足则 fail-fast 并提示 `ulimit -n`），并打印预算。
- **任务 Leader 固定 0 号槽**：站点 `crontab.yaml`、无分布式锁的 TLA 长任务、启动迁移门禁
  与 `seed.sql` 重放只在 `worker_index == 0` 执行（`tasks.run_on: "all"` 仅放开带 DB 租约
  的 `jobs` 消费，此时所有槽位的 `TasksStopped` 均受 10s 有界等待约束）。0 号槽交接期间
  错过的 cron tick 不补跑（关键对账任务应使用带 DB 租约的 `jobs` 自愈）。
- **稳态崩溃自愈**：某槽崩溃时仅按 `value_json` 重启该槽（100ms→5s 退避）；若 0 号槽在
  非换代期崩溃，旧进程已死，**不等 `TasksStopped`**，新 0 号槽 `Ready` 后立即 `OpenTasks`，
  其余槽位持续服务。`/health` 与 `GET` 暴露 `leader_status`，0 号槽未就绪时监控可告警。
- **进程内状态边界**：多 worker 下内存态（WS 房间、本地缓存、`audit` 环形缓冲、未接共享
  broker 的进程内 `bus`）按 worker 隔离；同实例跨 worker 的 WS/bus 广播须配置 Redis/Kafka
  等共享 broker，写入 `SKILL.md` 陷阱表。

### 6.3 滚动热换代（零丢连接 + 任务零双发 + 峰值进程 N+1）

1. **加锁与暂存**：任一 worker 上送 `Apply` → supervisor 抢全局锁 → CAS 校验并写入带
   `rollout_id` 的 `pending_json` → 记录内存级 `previous_doc`（上一代生效 doc 快照）→
   比对 sha 与 manifests 锁（均未变且非 `force=1` → 直接回 `unchanged: true`）。
2. **监听地址预检**：解析候选 `server.host/port`，与当前监听 `local_addr()`（IP+端口）
   **精确比较**；任一变化均在父进程预先绑定新 socket（失败即中止，旧代无损），旧监听 FD
   保留至全部旧代 worker 退出后再关闭。
3. **流水线逐槽替换（先 0 号 Leader 后其余槽，最多 1 个旧槽排空）**：对目标槽位依次执行：
   - spawn 新 worker（传入候选 doc + `rollout_id`）→ 完成装配、HTTP 就绪、任务闭门 →
     回报 `Ready`。
   - 向旧槽发停任务信号 → join 任务池（10s 上限；0 号槽超时则中止换代并恢复旧 0 号槽任务
     闸）→ 回 `TasksStopped`。
   - 向新槽发 `OpenTasks` 放闸，同时向旧槽发 `Commit` 让其排空退出；**若旧槽尚未退出，
     等待其退出（最长 `server.drain_timeout`，默认 30s，到期 SIGKILL 进程组）后再启动下一槽**，
     从而保证任意时刻峰值进程数不超过 **N+1**。
   - **扩缩容**（候选 `worker_processes = M`）：扩容 `M > N` 时滚完 `0..N-1` 后直接补 spawn
     `N..M-1`；缩容 `M < N` 时滚完 `0..M-1` 并提交后，再排空多余旧槽 `M..N-1`。
4. **全槽就绪后提交与应答**：
   - 全部目标槽位 `Ready` → supervisor 单事务按 `rollout_id` CAS 提交 `pending_json → value_json`。
     （若该 DB 提交失败且 0 号旧槽仍在监听，立即向旧 0 号槽重发 `OpenTasks` 恢复任务并中止。）
   - 提交成功后，才向**受理本次请求的旧 worker** 发最终放行，由其 flush `200 OK`
     `{applied:true, rollout_complete:true}`——调用方拿到成功时全集群已运行新代。
   - 若某槽重试 3 次仍失败或超过 `server.rollout_timeout`（默认 60s）：失败时将已换槽位
     回滚至 `value_json`（保持集群同代），接口返回 500/504（超时未提交则返回 202 + `rollout_id`
     供轮询）；**滚动计划内重试与强杀不计入全局崩溃熔断计数**。
5. **已提交后的回滚**：supervisor 内存保留 `previous_doc`，运维可调 `POST ?rollback=1`
   将其作为新候选重新滚动发布（`?revert=1` 仅清除未提交的 `pending_json`）。

### 6.4 与现有进程内热更的关系及资源预留

- 配置换代统一走子进程整体换代：`vars`、`db`、`auth.jwt_secret`、`plugins`、任务参数全部
  随新 worker 生效，`ReloadOutcome.restart_pending` 恒为空（监听地址变更记 `kept_listener`）。
- 子进程内 dev 模式 `src/` 的 JS 模块热重载保持不变。
- **升级与资源提示**：默认 `worker_processes: 1` 时稳态内存与升级前基本一致，滚动换代峰值
  为 N+1；调大 `worker_processes` 会按倍数放大常驻内存与连接数。`OJ_SUPERVISOR=off`
  单进程回退开关**仅限 YAML 模式**（DSN 模式依赖 supervisor 管表与全局锁，v1 不提供
  进程内回退，避免冻结段「写库成功但运行期不生效」的假热更）。`POST _system/config`
  收紧为 `superadmin` 属破坏性变更，需在 CHANGELOG 与迁移说明中点名。

### 6.5 跨平台零丢连接交接细节

- **Unix（Linux / macOS）**：
  - 父进程监听 FD **始终保持 `FD_CLOEXEC`**；仅在 worker 的 `Command::pre_exec` 闭包内用纯
    `libc::fcntl` 清除监听 FD 与该 worker 专属控制 FD 的 `CLOEXEC`，并调用
    **`libc::setpgid(0, 0)`** 让**每个 worker 独立成进程组组长**（闭包内禁分配/日志/环境变量
    修改）。否则 `--daemon` 下全体共享 supervisor 进程组，强杀进程组会误杀整个服务。
  - 所有控制/就绪管道两端均设 `O_CLOEXEC`（Linux `pipe2(O_CLOEXEC)`；macOS `pipe` + 双端
    `fcntl`），用 `cmd.env` 传参（禁 `std::env::set_var`）。
  - worker 接管顺序：`from_raw_fd` → **立即对监听 FD 和控制 FD 重设 `FD_CLOEXEC`**（防
    `exec.spawn`/JDBC 孙进程继承监听 socket 或撑住控制管道 EOF）→ `set_nonblocking(true)`
    → `from_std`；随后设置 `PR_SET_PDEATHSIG` 并复查 `getppid()`。父进程侧用
    `BorrowedFd`/`ManuallyDrop` 防提前关闭。
  - 排空：向旧 worker 发 `SIGTERM` → 超时 `kill(-worker_pid, SIGKILL)` 仅强杀该 worker
    进程组并 `wait` 回收（自行 `setsid` 脱离进程组的孙进程不在此列）。
- **Windows**：
  - 每 spawn 一个 worker，supervisor 都用**该 worker 专属的单次 GUID 命名管道**单独调用
    `WSADuplicateSocketW`（一个 `WSAPROTOCOL_INFOW` 不能复用于多个子进程），读取后即关闭。
    管道以 `FILE_FLAG_FIRST_PIPE_INSTANCE | PIPE_REJECT_REMOTE_CLIENTS` 创建，管道与命名
    停止事件均设显式 SDDL DACL（仅 `SYSTEM` 与创建者 SID 完全控制，worker 对事件仅需
    `SYNCHRONIZE`），名称含随机 GUID。
  - 句柄卫生：supervisor 所有句柄创建为不可继承（`bInheritHandle=FALSE`），worker 按名打开
    管道与事件，规避 Rust std `bInheritHandles=TRUE` 泄漏无关句柄。
  - socket 还原：初始化 Winsock 后按 `WSAPROTOCOL_INFOW` 的族/类型/协议调
    `WSASocketW(..., WSA_FLAG_OVERLAPPED | WSA_FLAG_NO_HANDLE_INHERIT)`，`set_nonblocking(true)`
    后交 Tokio IOCP；**禁用 `SO_REUSEADDR`**。
  - 优雅排空：向命名事件 `SetEvent`，worker 阻塞线程 `WaitForSingleObject` 触发停机；强杀经
    Job Object 终止整棵进程树。

## 7. 安全红线、白名单与脱敏

### 7.1 可写段白名单（fail-safe）

- **允许写入**：`vars`、`db`、`redis`、`blob`、`es`、`broker`、`kafkas`、`rabbits`、`smtp`、
  `ldap`、`auth`、`oidc`、`plugins`、`tasks`、`audit`、`db_query`、`db_trace`、`ws`、`work`、
  `chrome`、`http_sso`、`tenant`、`predict`、`mgmt`、`vector`、`db_access`、`db_client`、
  `db_session`、`db_export`、`db_import`，以及 `server` 的非引导子键（含
  `worker_processes`/`drain_timeout`/`rollout_timeout`；`reload_api` 在 DSN 模式锁定为 true；
  `host`/`port` 变更走父进程重绑）。
- **明确禁改**（写入或首启导入一律剔除/拒绝，并补 `http_sso` 等 `known_top_level_keys`
  防漂移测试）：`platform`、`fs`、`secrets`、`plugins_dir`、`mounts`，以及 CLI `--config`
  引导 DSN 自身。

### 7.2 三层脱敏与占位符回写还原

1. **值层**：URL/DSN 复用并增强 `secret::redact`，`user:pass@` userinfo 与 `?password=`
   查询参数统一打码为 `******`；`ENC[...]` 密文原样保留。
2. **键层**：键名词根命中 `pass`/`passwd`/`password`/`pwd`/`secret`/`token`/`cred`/`key`/
   `authorization` 的非 `ENC` 值 → `"******"`。
3. **结构层**：`auth`（仅放行 `anonymous_paths`/`signing_method`/cookie 开关/时长等安全标量）、
   `ldap`、`smtp`、`plugins` 等不透明子树默认叶子脱敏；**所有非敏感标量（端口、超时、
   时长、布尔值）必须进白名单**，配类型化 `Config` 字段对账单测防漏。
4. **占位符回写还原（防 GET→改→PUT 覆盖密钥）**：`PUT` 合并时，若某路径在当前存储值中
   为脱敏值，且客户端提交值恰为 `"******"`（或 DSN 中 `user:******@` 且 user/host/port
   与存储值一致），则仅将密钥部分替换回存储原值，**保留客户端对非密 query 参数（如
   `sslmode`）的修改**；若该路径在存储值中本非脱敏值或为新增键，提交字面量 `"******"`
   直接回 400。新增 e2e：`GET` → 改一个非密字段 → 整体 `PUT` → 密钥保持不变。
5. **安全备份导出**：`oj config export` 默认只导出已生效 `value_json` 原始存储 doc
   （`--include-pending` 才附带暂存），`ENC[...]` 保持密封不额外解密，不走 HTTP 明文导出。

### 7.3 逃生开关

- `OJ_CONFIG_OVERLAY=off`：忽略 `_oj_config` 表，强制从本地基线启动，输出 WARN 并在
  `GET _system/config` 标记 `"overlay_disabled": true`。
- `OJ_CONFIG_FALLBACK=<yaml路径>`：配合 `OJ_CONFIG_OVERLAY=off` 指定本地基线文件；若未提供
  且默认搜索也找不到 `config.yaml`，**直接报错退出**，禁止静默回落内置空默认导致业务裸奔。
- 配置库启动期不可达 → fail-fast；运行期不可达 → 不影响在途业务，`_system/config` 返回 503。

## 8. 实现落点

- **`oj/src/args.rs` / `src/config.rs` / `src/secret.rs`**：`--config` 顺序判定；
  `load_cfg_from_doc`（`serde_yaml::Value` 保持标量类型 + 文本回环 + `ENC` 解密）；
  `--config-dir` / `OJ_CONFIG_DIR`；`server.worker_processes` / `drain_timeout` /
  `rollout_timeout`；`secret::redact` 补 query 口令打码。
- **`oj/src/config_store.rs`（新）**：`_oj_config` DDL、`is_missing_table` 多方言匹配、
  首启校验导入（剔除禁改段）、带 `rollout_id` CAS 的 `pending_json`/`value_json` 事务、
  段白名单、三层脱敏与占位符还原（纯函数单测落此）。
- **`oj/src/supervisor/`（新）**：`mod.rs` 多槽位状态机、全局写锁、滚动/扩缩容/回滚与
  进程回收；`unix.rs`（`pre_exec` 纯 `fcntl` + `setpgid(0,0)`、`O_CLOEXEC` 管道、
  `PR_SET_PDEATHSIG`/`PR_SET_CHILD_SUBREAPER`、按组强杀）；`windows.rs`（逐 worker GUID
  管道 SDDL、`WSADuplicateSocketW`、命名事件、Job Object）；`ipc.rs` 长度前缀 JSON 帧。
- **`oj/src/serve_cmd.rs`**：拆 supervisor / worker 两角色；首启只装单个 db 插件读表；
  首代全槽 `Ready` 后触发 `daemon_ready::ok()`；worker 停机链路加 `server.drain_timeout`。
- **`oj/src/app.rs`**：`serve_graceful` / `serve_hot_reload` 支持传入继承的
  `TcpListener`；迁移/seed 与任务池支持按 `worker_index` 门控。
- **`serve/src/reload.rs` / `serve/src/tasks.rs`**：`PUT`/`DELETE`/`POST` 写路径改为经控制
  管道委托 supervisor；superadmin 校验（传完整 headers、拒绝匿名）；`GET`/`health` 汇总
  supervisor 元数据；`/tasks*` 非 Leader 转发；统一 `{code,msg,data}` 错误。
- **`oj/src/config_cmd.rs`（新）**：`oj config init [--dry-run]`（供 DBA 预建表/预检导入）与
  `oj config export [--include-pending]`（本机导出密封配置备份）。首个 superadmin 通过
  无 auth 回环引导 + sample 登录端点创建，不在 core 重复实现 JWT 签发。

## 9. 测试计划

- **单测**：`--config` 顺序判定与 `--config-dir` 确定性；`is_missing_table` 数值/字符串
  vendor_code 与 SQLite 消息；首启导入剔除禁改段且先校验；`pending_json` JSON `null` 墓碑
  与 `rollout_id` CAS；段白名单；三层脱敏 + 占位符还原（含 query 参数保留）+ 结构层对账；
  `load_cfg_from_doc` 空表与现行 YAML 逐字节等价。
- **集成（本机 PG/MySQL 容器，env-gated）**：
  - 空库自动建表 + 导入；无 DDL 权限账号读已存在表；配置库运行期宕机业务正常、CRUD 503。
  - `PUT vars` → 全槽 `vars.get()` 生效后才返回 200；`PUT auth/db` → 新密钥与新连接池生效。
  - 静态合法但运行期不可达 → 已换槽位回滚旧代，`value_json` 不污染，崩溃重启仍读最后可用配置。
  - 并发 `PUT`（含 `?apply=0`）在锁外零 DB 写入，冲突请求 409 不污染在途 `rollout_id`。
- **跨平台热换代与多 worker e2e（Linux/macOS/Windows 三端 CI）**：
  - `worker_processes: 4` 连接分散到全部 worker；`/tasks*` 打到任意槽位均路由到 0 号 Leader；
    单槽崩溃仅重启该槽；0 号槽稳态崩溃后 cron 自动恢复且 `/health` 如实反映 `leader_status`。
  - 滚动换代期间持续短请求 + 长连接：零丢请求；任意时刻进程数 ≤ N+1；全部槽位就绪前调用方
    不收到 `applied:true`；扩缩容（1↔4）无残留旧槽；无僵尸/孤儿占端口。
  - Unix 验证 `setpgid(0,0)` 后强杀单槽不误伤兄弟进程、控制 FD `CLOEXEC` 不破坏 EOF 检测；
    Windows 验证逐 worker `WSADuplicateSocketW`、无控制台形态与 Job Object 回收。
- **权限与安全 e2e**：普通用户 GET 200 且打码、写 403；匿名路径命中 `_system` 仍 401；
  cookie+CSRF 会话可写；无 auth 回环引导创建首个 superadmin；`DELETE auth` 无
  `?confirm=reset-auth` 拒绝；YAML 模式写 409；YAML 模式 `OJ_SUPERVISOR=off` 回退可用。

## 10. 非目标（v1 不做）

- 轮询监听配置表自动热更（仍由 `_system/config` 显式触发）。
- 多实例配置自动广播（逐实例调用或滚动重启，`sha256`/`stored_sha256` 供对账）。
- 配置变更历史表与持久化跨重启回滚（内存 `previous_doc` 支持 `?rollback=1`；`pending_json`
  支持 `?revert=1`；长期备份用 `oj config export`）。
- YAML 文件模式下通过 `_system/config` 反写 `config.yaml`；DSN 模式下的 `OJ_SUPERVISOR=off`
  进程内热更回退；core CLI 代签 JWT。
- JS handler 直接读写 `DB("--config")`（v1 仅 core 内部使用）。
- 管理前端页面本身（API 先行）。

## 11. 文档红线

- 版本推进 + `CHANGELOG.md`（显著标注：默认进程形态变为父子进程、`POST` 收紧为
  `superadmin`、多 worker 容量换算与 N+1 内存预留、最坏滚动耗时 `N × (boot + drain_timeout)`
  与异步 `202 + rollout_id` 轮询、`terminationGracePeriodSeconds >= drain_timeout + 10s`）。
- `docs/devkit/` 四件同步（`_system/config` CRUD/状态码/占位符语义、`--config` DSN 与
  `--config-dir`、`server.worker_processes` 与 0 号任务 Leader、跨 worker WS/bus 需共享
  broker、排障陷阱进 `SKILL.md`）；`docs/ops-manual.md` 更新 systemd/K8s 探针与停机时间
  （注明 `ExecStartPost` 探 `/health` 依赖 `server.reload_api: true`，
  `TimeoutStopSec >= server.drain_timeout + 10s`）；`cargo xtask build` +
  `cargo test --release -p xtask`。

---

## 附录 A：2026-11-11 初稿与四方评审记录（历史备查）

初稿方案为「`config.yaml` 为底 + `_oj_config` 逐段覆盖 + `sample/src/admin/config` 写表 +
手动 `POST _system/config`」。2026-11-11 四方评审（运维 SRE / 架构 / 产品 / 工程 builder-check）
共 19 条发现，其中仍被本版继承的结论：

1. **事实勘误**：`vars/oidc/db_query/db_trace/ws` 自 v0.1.122 D4 起冻结在复用 `Backend` 的
   `StableState` 中；core 非 dev 的 sqlx 仅 sqlite 驱动，读配置表必须走引导库 `DataAccessor`
   （同 `_oj_sequences`）；`http_sso` 在结构体中但不在 `known_top_level_keys`，需补防漂移测试。
2. **采纳的安全与运维机制**：三层脱敏（`effective` 与表值同一函数）；禁改黑名单改白名单
   （deny `platform/fs`/`secrets`/`plugins_dir`/`mounts`）；合并产物经 YAML 文本回环再进
   `load_cfg`；SELECT 优先建表；多实例以 `cfg_sha256` 对账；跨环境 restore 后人工核对；
   `ENC[...]` 随机化不可重新 seal 比对。
3. **已被本版取代的待定项**：热通道定级由父子进程热换代整体解决；坏行锁死由「先校验后
   暂存 + 全槽 `Ready` 后提交 + `OJ_CONFIG_FALLBACK`」解决；触发动线收进 `_system/config`
   CRUD 并加 `superadmin` 门禁。

## 附录 B：2026-12-13 两轮五方专家评审修订记录

参与角色：专家工程师（Rust/V8/FFI）、专家架构师、跨平台架构师、部署工程师（SRE）、产品/DX，
外加独立 builder-check。第一轮 40+ 条发现已全部落入正文；第二轮针对「`pending_json` 暂存 +
nginx 多 worker 滚动」的复审及处理如下：

| 第二轮发现（来源） | 处理 |
|---|---|
| worker 在抢 supervisor 锁前先写 `pending_json`，并发请求污染在途暂存（架构 R2-B1） | **采纳**：worker 仅静态预检并上送补丁；supervisor 先抢全局锁（409 零副作用），由它写带 `rollout_id` 的暂存并下发不可变快照 |
| 0 号槽提交即回 200，后续槽失败致调用方误判且混代不可回滚（工程/产品/SRE） | **采纳**：改为全部目标槽 `Ready` 后才事务提交并放行调用方 200；失败回滚已换槽位至 `value_json`；超 60s 返回 202 + `rollout_id` 轮询；supervisor 内存保留 `previous_doc` 支持 `POST ?rollback=1` |
| 逐槽串行等 30s 排空致滚动长达数分钟，或不等待则峰值 2N 进程（架构/SRE） | **采纳**：流水线滚动但限制**最多 1 个旧槽排空**，峰值严格 N+1；文档给出最坏耗时公式；supervisor 停机改为全部 worker 共享同一全局 `drain_deadline` |
| 热改 `worker_processes` 扩缩容缺失、0 号槽稳态崩溃等死进程 `TasksStopped` 死锁（工程/架构） | **采纳**：补齐 N→M 扩缩容流程；稳态 0 号槽重启跳过 `TasksStopped` 直接放闸，并暴露 `leader_status` |
| 滚动期 `GET`/`base_sha256` 读旧槽本地状态致 LB 轮询抖动（架构/产品/SRE） | **采纳**：`GET`/`health` 经 IPC 返回 supervisor 权威元数据，本槽代际单列 `worker_sha256`；CAS 由 supervisor 执行 |
| N worker 下 `/tasks*` 打到非 Leader 假停止、启动迁移/seed 并发跑 N 次（SRE/架构） | **采纳**：`/tasks*` 非 Leader 经 IPC 转发 0 号槽；迁移门禁与 seed 仅 0 号槽执行 |
| `--daemon` 下未 `setpgid` 致按组强杀误杀全服务；控制 FD 未重设 `CLOEXEC` 破坏 EOF；Windows 单 blob 不能复用于 N 进程（跨平台/工程） | **采纳**：每 worker `pre_exec` 调 `setpgid(0,0)`；监听与控制 FD 均重设 `CLOEXEC` + `getppid()` 复查；Windows 逐 worker 单独 `WSADuplicateSocketW` |
| FFI `connect(dsn)` 无法传 `max_connections=1`、容量公式引用不存在的键（工程） | **采纳**：改为经 `DbBackendRegistry` 建池化句柄（沿用插件默认池上限），按真实配置项给换算公式 |
| DSN `config_dir` 随首启 YAML 是否存在而漂移（SRE） | **采纳**：固定 `--config-dir > OJ_CONFIG_DIR > CWD` |
| `OJ_SUPERVISOR=off` 在 DSN 模式假热更（工程/SRE） | **采纳**：该开关限定仅 YAML 模式可用 |
| `DELETE` 暂存无墓碑、受保护段无重置出口、`apply_status` 枚举不全、API 面过宽（产品/架构） | **采纳**：JSON `null` 作暂存墓碑；`?confirm=reset-<section>` 显式解锁；补 `applying`/`degraded`；砍掉单段 `/{section}` 子路由与 core 代签 JWT（保留回环引导 + `oj config init/export`） |
| `0=auto` 惊群/RLIMIT_NOFILE/子收割者/cron 漏拍说明（跨平台/SRE） | **采纳**：cgroup CPU 告警 + `RLIMIT_NOFILE` 检查；Linux `PR_SET_CHILD_SUBREAPER`；注明 cron tick 不补跑与同实例 WS/bus 需共享 broker |
