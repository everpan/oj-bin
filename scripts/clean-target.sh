#!/usr/bin/env bash
# 回收 target/ 中可廉价重建的陈旧产物：历史哈希的测试二进制（每个静态链 ~120MB V8）
# 与 debug 残留。保留第三方依赖 .rlib 与 gn_out，下次 cargo test 仅需重链当前测试二进制。
# 背景：Cargo 稳定版自动 GC 只清 ~/.cargo 全局缓存，不清 target/（cargo#13136）。
set -euo pipefail
cd "$(dirname "$0")/.."

before=$(du -sk target 2>/dev/null | awk '{print $1; exit}'); before=${before:-0}
find target/release/deps -maxdepth 1 -type f \( ! -name '*.*' -o -name '*.exe' \) -delete 2>/dev/null || true
rm -rf target/debug
after=$(du -sk target 2>/dev/null | awk '{print $1; exit}'); after=${after:-0}
echo "target: $(( (before - after) / 1024 )) MiB freed (now $(( after / 1024 )) MiB)"
