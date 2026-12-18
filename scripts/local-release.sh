#!/usr/bin/env bash
set -euo pipefail

# 本地三平台发行编排器（spec：docs/2026-12-16-local-release-design.md）。
#
# 三腿（与 CI release.yml 矩阵严格同构）：
#   aarch64-apple-darwin        本机原生（host == target，全量含 smoke）
#   x86_64-unknown-linux-gnu    Apple container 跑 amd64 ubuntu:20.04（Rosetta）内原生构建
#                               （glibc 2.31 基线/deploy.sh ldd 收纳/plugins.lock dlopen 全同构）
#   x86_64-pc-windows-msvc      cargo-xwin 交叉（clang-cl + xwin SDK）；smoke/plugins.lock/
#                               测试本地无运行面，显式跳过留痕，CI 腿兜底
#
# 分步缓存（L0 工具链 → L1 registry → L2 jdbc jar[宿主机 gradlew shadowJar，三腿复用] →
# L3 三腿编译 → L4 打包 → L5 发布）：
#   L3 跳过判据 = .oj-release-cache/<triple>.key 记 `rustc-hash:lock-sha`，与现值一致且
#   目标独有插件产物在 → 整腿编译跳过（deploy.sh 内的 xtask build 仍会执行：编译 no-op、
#   只做归置拷贝，顺带恢复 bin/ 里可能被上一腿覆盖的主程序）。
#
# 用法:
#   bash scripts/local-release.sh [triples...] [flags]
#   triples 缺省全量；可传子集（如只重发 windows: x86_64-pc-windows-msvc）
# flags:
#   --publish       真实发布 npm（缺省 DRY_RUN=1 只装配+断言，绝不 publish）
#   --release-gh    发布 GitHub Release（须本地已打好 v<version> tag；immutable：已存在即拒）
#   --with-tests    跑测试（mac 原生 + linux 容器内；windows 本地无运行面，永远跳过）
#   --force-build   忽略 L3 marker 强制重编
#   --leg linux-inner  容器内自调用模式（勿手跑；执行 linux 腿的 build+package+smoke[+test]）
#
# 前置（preflight 逐项校验，缺啥报啥）：
#   rustup target: x86_64-pc-windows-msvc；cargo-xwin；ninja+cmake（rdkafka-sys windows 交叉）；
#   container CLI；JDK 21+（jdbc jar）；node/npm；bsdtar（macOS 自带）。
#
# 产物: dist/oj-v<version>-<triple>.{tar.gz,zip} + .sha256；npm staging 断言与 CI 同款。

PROJECT_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$PROJECT_ROOT"

VERSION=$(awk -F'"' '/^version =[[:space:]]*"/ { print $2; exit }' oj/Cargo.toml)
[[ -n "$VERSION" ]] || { echo "Error: 解析不到 oj/Cargo.toml version" >&2; exit 1; }
TAG="v${VERSION}"

CACHE_DIR="$PROJECT_ROOT/.oj-release-cache"
IMAGE="oj-local-builder:linux-amd64"
T_MAC=aarch64-apple-darwin
T_LINUX=x86_64-unknown-linux-gnu
T_WIN=x86_64-pc-windows-msvc
ALL_TRIPLES=("$T_MAC" "$T_LINUX" "$T_WIN")

DO_PUBLISH=0; DO_GH=0; WITH_TESTS=0; FORCE_BUILD=0; LEG=""
TRIPLES=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    --publish) DO_PUBLISH=1 ;;
    --release-gh) DO_GH=1 ;;
    --with-tests) WITH_TESTS=1 ;;
    --force-build) FORCE_BUILD=1 ;;
    --leg) LEG="${2:?--leg 需要值}"; shift ;;
    -h|--help) grep '^#' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) TRIPLES+=("$1") ;;
  esac
  shift
done
[[ ${#TRIPLES[@]} -gt 0 ]] || TRIPLES=("${ALL_TRIPLES[@]}")
# triple 合法性（防手滑传错 triple 静默产错包）
for t in "${TRIPLES[@]}"; do
  ok=0; for a in "${ALL_TRIPLES[@]}"; do [[ "$t" == "$a" ]] && ok=1; done
  [[ $ok == 1 ]] || { echo "Error: 未知 triple '$t'（可选: ${ALL_TRIPLES[*]}）" >&2; exit 1; }
done

STAGE=0
stage() { # <名>：阶段横幅 + 计时起点
  STAGE=$((STAGE+1))
  echo ""
  echo "━━[$(printf '%02d' $STAGE)] $1 ━━"
  STAGE_T0=$(date +%s)
}
# 同行闭合的 `}` 前必须 `;`：紧随字符串的裸 `}` 会被当参数而非组闭合保留字（EOF 报错
# 与出错的行号无关，极易误诊为其它语法问题）。
stage_done() { local now; now=$(date +%s); echo "  ✓ $((now - STAGE_T0))s"; }

die() { echo "Error: $*" >&2; exit 1; }

# 目标独有插件产物路径（L3 缓存命中判据的「产物在」检查）。
plugin_artifact() { # <triple>
  case "$1" in
    *windows*) echo "bin/plugins/$1/oj-auth.dll" ;;
    *darwin*)  echo "bin/plugins/$1/liboj-auth.dylib" ;;
    *)         echo "bin/plugins/$1/liboj-auth.so" ;;
  esac
}

# L3 缓存键：rustc 版本 + Cargo.lock sha。工具链/依赖图任一变化 → 自动失效重建。
cache_key() {
  local rh
  rh=$(rustc -vV | awk '/^commit-hash: /{print $2; exit}')
  [[ -n "$rh" ]] || rh="unknown"
  echo "${rh}:$(shasum -a 256 Cargo.lock | awk '{print $1}')"
}
build_cached() { # <triple>
  local key_file="$CACHE_DIR/$1.key" key now
  if [[ $FORCE_BUILD != 1 && -f "$key_file" && -f "$(plugin_artifact "$1")" ]]; then
    key="$(cache_key)"
    now="$(cat "$key_file")"
    if [[ "$now" == "$key" ]]; then
      echo "  cache hit（rustc/lock 未变，产物在）→ 跳过编译"
      return 0
    fi
  fi
  return 1
}

# ───────────────────────── 容器内自调用腿（linux-inner）─────────────────────────
if [[ "$LEG" == "linux-inner" ]]; then
  stage "linux-inner: L3 编译（容器内原生 x86_64，CARGO_TARGET_DIR=target-linux）"
  export CARGO_TARGET_DIR="$PROJECT_ROOT/target-linux"
  if build_cached "$T_LINUX"; then stage_done; else
    cargo xtask build
    printf '%s' "$(cache_key)" > "$CACHE_DIR/$T_LINUX.key"
    stage_done
  fi
  stage "linux-inner: L4 打包（deploy.sh：ldd 收纳 glibc + 启动器 + smoke 门禁）"
  bash scripts/deploy.sh
  stage_done
  if [[ "${OJ_SKIP_TESTS:-1}" != "1" || $WITH_TESTS == 1 ]]; then
    stage "linux-inner: 测试（release，skip infinite_loop，与 CI 同款）"
    cargo test --workspace --release -- --skip infinite_loop
    stage_done
  fi
  exit 0
fi

# ───────────────────────────────── 外层编排 ─────────────────────────────────
stage "preflight（工具链逐项校验）"
command -v rustc >/dev/null  || die "缺 rustc"
command -v container >/dev/null || die "缺 container CLI（Apple container）"
command -v java >/dev/null   || die "缺 JDK（jdbc 桥 jar 需要）"
[[ -f java/jdbc-bridge/gradlew ]] || die "缺 java/jdbc-bridge/gradlew（L2 jdbc 桥 jar 构建入口）"
command -v npm >/dev/null    || die "缺 npm"
bsdtar --version >/dev/null 2>&1 || die "缺 bsdtar"
need_win=0; need_linux=0
for t in "${TRIPLES[@]}"; do
  case "$t" in *windows*) need_win=1 ;; "$T_LINUX") need_linux=1 ;; esac
done
if [[ $need_win == 1 ]]; then
  command -v cargo-xwin >/dev/null || die "缺 cargo-xwin（cargo install --locked cargo-xwin）"
  rustup target list --installed | grep -q '^x86_64-pc-windows-msvc$' || die "缺 rust target x86_64-pc-windows-msvc（rustup target add x86_64-pc-windows-msvc）"
  command -v clang-cl >/dev/null   || die "缺 clang-cl（macOS: ln -sf \"\$(xcrun --find clang)\" /opt/homebrew/bin/clang-cl）"
  command -v cmake >/dev/null      || die "缺 cmake（rdkafka-sys windows 交叉需要）"
  command -v ninja >/dev/null      || die "缺 ninja（rdkafka-sys windows 交叉的 cmake 生成器）"
  # 本地交叉两条 C 链的实测配方（2026-12-19，cargo-xwin + homebrew llvm）：
  #   1) rdkafka-sys：clang-cl 把 -Wincompatible-pointer-types 当硬错（CI 真 MSVC 不报）→
  #      TARGET_CFLAGS 加 -Wno-error=incompatible-*（cmake 首次 configure 必须带——缓存
  #      build 目录不重配，失败后先删 target/<triple>/release/build/rdkafka-sys-*）；
  #      链接期 CRT 混链（C /MD vs rust +crt-static）由 CI _CL_=-MT + link.exe 兜底，
  #      本地 lld-link 不解 dllimport-静态库——win 腿本地只到 check/build 为止（见下）。
  #   2) aws-lc-sys：自身编译器探针裸调 clang-cl、无视 CC/CFLAGS_<target> 注入 →
  #      用 MSVC 语义的 INCLUDE env 给头路径（cc/clang-cl 原生认）：
  #      INCLUDE="<xwin>/crt/include;<xwin>/sdk/include/{ucrt,um,shared,winrt}"。
  # 终局判定：cargo xwin check --workspace --all-targets 绿 = Rust 面+构建脚本全过；
  # 最终 link 闸门在 CI windows 腿（plugin-matrix/release.yml）。
  nasm -v >/dev/null 2>&1          || die "缺 nasm（aws-lc-sys windows 汇编需要：brew install nasm）"
fi
mkdir -p "$CACHE_DIR" dist
stage_done

stage "L1 cargo fetch（registry 共享缓存）"
cargo fetch --locked
stage_done

# L2：jdbc 桥 jar 一次构建、三腿复用（xtask stage_jdbc_bridge 需要
# java/jdbc-bridge/build/libs/oj-jdbc-bridge.jar；与 CI release.yml 同款 gradlew
# shadowJar）。jar 缺失时才重建——容器内 linux 腿无 JDK，依赖此处宿主机预产。
stage "L2 jdbc 桥 jar（gradlew --no-daemon shadowJar）"
JDBC_JAR="java/jdbc-bridge/build/libs/oj-jdbc-bridge.jar"
if [[ ! -f "$JDBC_JAR" || $FORCE_BUILD == 1 ]]; then
  (cd java/jdbc-bridge && ./gradlew --no-daemon shadowJar)
fi
[[ -f "$JDBC_JAR" ]] || die "L2 jdbc 桥 jar 未产出：$JDBC_JAR"
stage_done

for t in "${TRIPLES[@]}"; do
  case "$t" in
  # ── mac 腿：本机原生 ──
  "$T_MAC")
    stage "mac: L3 编译（host 原生 $t）"
    if build_cached "$t"; then stage_done; else
      cargo xtask build
      printf '%s' "$(cache_key)" > "$CACHE_DIR/$t.key"
      stage_done
    fi
    stage "mac: L4 打包（deploy.sh，smoke 门禁原生执行）"
    bash scripts/deploy.sh
    stage_done
    if [[ $WITH_TESTS == 1 ]]; then
      stage "mac: 测试（release，skip infinite_loop）"
      cargo test --workspace --release -- --skip infinite_loop
      stage_done
    fi
    ;;

  # ── windows 腿：cargo-xwin 交叉 ──
  "$T_WIN")
    stage "win: L3 编译（cargo-xwin 交叉 $t）"
    if build_cached "$t"; then stage_done; else
      OJ_CARGO_WRAPPER=xwin OJ_XTASK_TARGET="$t" CMAKE_GENERATOR=Ninja \
        cargo xtask build --target "$t"
      printf '%s' "$(cache_key)" > "$CACHE_DIR/$t.key"
      stage_done
    fi
    stage "win: L4 打包（deploy.sh 覆盖 triple → zip；smoke 本地无运行面显式跳过）"
    # OJ_CARGO_WRAPPER 必须随包传：deploy.sh 内部的 `cargo xtask build`（归置拷贝）
    # 也要在 xwin 环境下跑，否则裸 cargo 对 windows-msvc 目标直接编不过。
    OJ_CARGO_WRAPPER=xwin OJ_RELEASE_TRIPLE="$t" OJ_SKIP_SMOKE=1 bash scripts/deploy.sh
    stage_done
    ;;

  # ── linux 腿：Apple container amd64（Rosetta）内原生 ──
  "$T_LINUX")
    stage "linux: L0 构建镜像（apt+rustup 层缓存，一次构建永久命中）"
    # image ls 子命令双形态兜底（container 版本差异：image ls / images ls）。
    { container image ls 2>/dev/null || container images ls 2>/dev/null; } | grep -q "$IMAGE" || \
      container build -a amd64 -f scripts/Dockerfile.local-builder -t "$IMAGE" "$PROJECT_ROOT"
    stage_done
    mkdir -p "$CACHE_DIR/linux-cargo-home" "$CACHE_DIR/linux-rustup-home"
    stage "linux: 容器内 L3+L4+smoke$([[ $WITH_TESTS == 1 ]] && echo '+测试')（bind-mount 实时仓 + 持久 cargo/rustup 卷）"
    container run --rm --arch amd64 \
      --cpus "$(sysctl -n hw.ncpu)" --memory 16g \
      --mount "type=bind,source=$PROJECT_ROOT,target=/work" \
      --mount "type=bind,source=$CACHE_DIR/linux-cargo-home,target=/usr/local/cargo" \
      --mount "type=bind,source=$CACHE_DIR/linux-rustup-home,target=/usr/local/rustup" \
      "$IMAGE" bash scripts/local-release.sh --leg linux-inner \
      $( [[ $WITH_TESTS == 1 ]] && echo "--with-tests" )
    stage_done
    ;;
  esac
done

# ── L5 npm（本地 = local 鉴权模式：OIDC 不在 → npm whoami 预检 + ~/.npmrc 凭据）──
stage "npm$([[ $DO_PUBLISH == 1 ]] && echo ' 真实发布' || echo ' dry-run 装配（加 --publish 真发）')"
if [[ $DO_PUBLISH == 1 ]]; then
  bash scripts/npm-publish.sh "$TAG"
else
  DRY_RUN=1 bash scripts/npm-publish.sh "$TAG"
fi
stage_done

# ── GitHub Release（可选；immutable：已存在即拒，不覆盖）──
if [[ $DO_GH == 1 ]]; then
  stage "GitHub Release（$TAG）"
  git rev-parse -q --verify "refs/tags/$TAG" >/dev/null || die "本地无 $TAG tag——先 git tag -a $TAG 并 push，再 --release-gh"
  if gh release view "$TAG" -R everpan/oj-bin >/dev/null 2>&1; then
    die "release $TAG 已存在（immutable 不可覆盖）；如需重发先删 release 与远端 tag"
  fi
  # globs 全部钉住本版本前缀：dist/ 保留历史版本包（deploy.sh 不清空），裸 *.sha256
  # 会把旧版本校验和一起传进本 release。
  gh release create "$TAG" --title "$TAG" --generate-notes \
    dist/oj-v${VERSION}-*.tar.gz dist/oj-v${VERSION}-*.zip dist/oj-v${VERSION}-*.sha256
  stage_done
fi

echo ""
echo "━━ 完成：dist/ 产物 ━━"
ls -la dist/ | grep "oj-v${VERSION}-"
[[ $DO_PUBLISH == 1 ]] && echo "npm: @oj-bin/oj@$VERSION 已发布" || echo "npm: dry-run 完成（真实发布加 --publish）"
