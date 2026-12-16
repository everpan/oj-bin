# 本地三平台发行与 npm 发布流水线设计（local-release）

日期：2026-12-16
状态：实施中
上游参照：`.github/workflows/release.yml`（CI 同构基准）、`scripts/deploy.sh`、`scripts/npm-publish.sh`、`tools/xtask/src/main.rs`

## 1. 背景与目标

CI release 三腿（linux-gnu / macos / windows-msvc）2026-12-15 实测两条腿栽在 hosted runner
基建（linux runner 掉线、macos runner 未获配），重跑成本高且不可控。目标：把发行全过程
搬到本地 macOS（Apple Silicon）单机完成——三平台交叉编译、打包、发布门禁、npm 发布到
npmjs.org 全流程脚本化，且**分步缓存**让首次之后的重发呈分钟级。

非目标：不替代 CI（CI 仍是发布后的独立置信面）；不新增发行 triple（与 CI 矩阵严格同构：
`aarch64-apple-darwin` / `x86_64-unknown-linux-gnu` / `x86_64-pc-windows-msvc`）；
不做 x86_64-darwin / musl（npm os_cpu 映射与主包 optionalDependencies 均未覆盖）。

## 2. 三腿架构（决策表）

| triple | 构建方式 | 依据 | 完整性 |
|---|---|---|---|
| aarch64-apple-darwin | 本机原生（host == target） | 零交叉 | 打包/smoke/plugins.lock/测试 全量 |
| x86_64-unknown-linux-gnu | Apple `container` 跑 **amd64** ubuntu:20.04（Rosetta）内原生构建 | 2026-12-16 探针实锤：`uname -m`=x86_64；glibc 2.31 基线与 Dockerfile/CI 同构；deploy.sh 的 ldd glibc 收纳、xtask plugins.lock 的 dlopen 预检、xtask smoke 全部原样可用 | 全量（含 cargo test） |
| x86_64-pc-windows-msvc | `cargo-xwin`（clang-cl + xwin SDK）交叉 | 2026-12-16 `cargo xwin check --all-targets` 零警告实锤（SDK 已缓存） | 编译+打包；smoke/plugins.lock/测试本地不可行（无 Windows 运行面），诚实跳过并留痕，CI 腿背书 |

关键取舍：
- linux 腿**不用** cargo-zigbuild/二次交叉：容器内原生 = 与 CI 完全同构，避免 zig cc 对
  rdkafka/aws-lc/v8 的交叉面不确定性；慢的代价由镜像层缓存 + 持久化 target 卷摊平。
- windows 腿 smoke/lock/测试本地跳过是**能力边界**而非省略：mac 上无 PE 运行面，
  dlopen .dll 不可行；npm-publish.sh 的布局断言（包根 oj.exe/plugins/devkit）仍全量生效。
- 复用 `container` 命令而非 docker（用户环境约定：macOS 原生容器优先）。

## 3. 分步缓存（staged cache）

| 层 | 内容 | 载体 | 失效条件 |
|---|---|---|---|
| L0 工具链 | rust target、cargo-xwin+`~/.xwin` SDK、`oj-local-builder:linux-amd64` 镜像（apt+rustup 层缓存）、JDK/gradle wrapper | 本机持久 | 手动升级 |
| L1 registry | `cargo fetch --locked` | `~/.cargo` 共享 | Cargo.lock 变更自动增量 |
| L2 jdbc 桥 jar | `gradlew shadowJar` 一次构建三腿复用（平台无关） | `java/jdbc-bridge/build/libs/` | jar 缺失时重建 |
| L3 依赖+全量编译 | `target/<triple>/release`（含 rusty_v8 预编译、aws-lc、rdkafka 等 C 面产物）；container 腿 target 在 bind-mount 卷内持久 | `target/`（host 共享目录） | rustc 版本或 Cargo.lock sha 变化（marker 失配）→ 重建；同版本增量 |
| L4 打包 | deploy.sh 复制+归档 | `dist/` | 每次重跑（秒级） |
| L5 发布 | npm staging + publish | registry（幂等 skip） | 已发布即 skip |

L3 的跳过判据：`.oj-release-cache/<triple>` 记 `rustc-commit-hash + Cargo.lock-sha256 +
xtask-mtime`，匹配且产物二进制存在 → 整腿编译跳过（`--force-build` 强制）。

## 4. 代码改动面（单一真相源原则：本地与 CI 产物同形）

1. **xtask**：新增 `--target <triple>`（env `OJ_XTASK_TARGET` 等效）与 `OJ_CARGO_WRAPPER`
   （如 `xwin`，前置注入 cargo 参数）。产物源路径 `target/<t>/release`、产物/插件/主程序
   命名按 **target triple** 推导（替换 `cfg!(target_os=…)` 硬编码）；`target != host` 时
   跳过 plugins.lock（跨平台不可 dlopen，目标平台原生构建时才生成——CI 三腿均原生，不受影响）。
2. **deploy.sh**：`OJ_RELEASE_TRIPLE` 覆盖 host triple；windows triple → 产 zip（bsdtar）；
   `OJ_SKIP_SMOKE=1` 显式跳过 smoke（仅交叉不可运行腿允许）。不覆盖时行为与今日逐字节一致
   （CI 零影响）。
3. **npm-publish.sh**：鉴权模式自动分派——OIDC 环境在（CI）→ 现行严格 OIDC-only 路径逐字节
   保持；OIDC 不在（本地）→ `npm whoami` 预检 + `~/.npmrc` 凭据直发（允许 NODE_AUTH_TOKEN）。
4. **scripts/Dockerfile.local-builder**（新增）：FROM ubuntu:20.04 + Dockerfile 同款 apt 集 +
   rustup，无 COPY（源码永远走 bind-mount 实时态，镜像层天然缓存）。
5. **scripts/local-release.sh**（新增）：编排器 + `--leg linux-inner` 自调用模式（容器内只跑
   构建/打包/smoke/测试单腿）。阶段化输出 + 每阶段计时。

## 5. BDD 验收场景

```gherkin
场景: 三平台本地全量发行
  当 执行 bash scripts/local-release.sh --dry-run-publish
  那么 dist/ 下出现三个 triple 的归档（tar.gz×2 + zip×1）+ 各自 .sha256
  且 mac 腿 smoke 过、linux 腿（容器内）smoke 过、windows 腿 smoke 显式 skip 留痕
  且 npm staging 布局断言全过（4 包装配完毕，不发）

场景: 分步缓存命中
  假设 L3 marker 与 rustc/lock 匹配且二进制在
  当 二次执行同一命令
  那么 三腿编译阶段全部 skip（日志显式 "cache hit"），全程分钟级

场景: 本地 npm 发布
  当 ~/.npmrc 具 npmjs 凭据且执行 bash scripts/local-release.sh --publish
  那么 npm-publish.sh 走 local 模式（npm whoami 预检过）发布 4 包
  且 发布后置信（os/cpu/tarball 清单断言）与 CI 同款通过

场景: CI 零影响
  当 CI（带 OIDC 环境）跑 npm-publish.sh / deploy.sh / xtask build（无新 env）
  那么 行为与改动前逐字节一致
```

## 6. 风险与已知限制

- **Rosetta 性能**：amd64 容器内 v8/rdkafka 首编慢（一次性），target 卷持久后增量快。
- **rdkafka-sys windows 交叉**：cmake 生成器需 Ninja + clang-cl 组合，实施时真机验证；
  若不可行，回退方案为 windows 腿插件沿用 CI 产物（登记为已知限制）。
- **immutable release**：GitHub release 资产发布后不可覆盖，本地 `--release-gh` 仅创建缺失项。
- **npm 本地发布凭证**：需要用户 `npm login`（granular token 或经典登录）；2FA 场景 npm CLI
  走 OTP 或 bypass-2FA token。
