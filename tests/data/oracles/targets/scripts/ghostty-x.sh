#!/usr/bin/env bash
# Cross-build libghostty-vt (herdr's vendored snapshot 1.3.2-HEAD-+44f2a44df) with Zig 0.16.0.
# Usage: ghostty-x.sh <zig-target> [extra zig build args]
# Mirrors herdr crates/ghostty-vt/build.rs flags.
set -uo pipefail
P="${P:-${TMPDIR:-/tmp}/port}"
Z="$1"; shift
SRC="$P/ghostty/libghostty-vt"
OUT="$P/ghostty/out-$Z"
export ZIG_GLOBAL_CACHE_DIR="$P/ghostty/zig-global"
export ZIG_LOCAL_CACHE_DIR="$P/ghostty/zig-local-$Z"
mkdir -p "$P/out"
LOG="$P/out/ghostty-$Z.log"
cd "$SRC"
start=$(date +%s)
timeout 1200 zig build --prefix "$OUT" -Demit-lib-vt -Doptimize=ReleaseFast -Dsimd=true \
  "-Dtarget=$Z" "-Dversion-string=$(cat VERSION)" -Demit-xcframework=false "$@" >"$LOG" 2>&1
rc=$?
end=$(date +%s)
echo "zig-target=$Z rc=$rc seconds=$((end-start)) log=$LOG"
tail -15 "$LOG"
ls -la "$OUT/lib" 2>/dev/null
