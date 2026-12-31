#!/usr/bin/env bash
# LuaJIT (luajit-src via mlua vendored) cross-build probes for aarch64-apple-darwin.
# Usage: ljx.sh <case> where case = nosys | darwin | hrt
set -uo pipefail
P="${P:-${TMPDIR:-/tmp}/port}"
CASE="$1"
export CARGO_TARGET_DIR="$P/ljx/target-$CASE"
export RUSTFLAGS="--sysroot=$P/sysroot"
export ZIG_GLOBAL_CACHE_DIR="$P/zigcache" ZIG_LOCAL_CACHE_DIR="$P/zigcache-local"
export CC_aarch64_apple_darwin="$P/bin/zcc-aarch64-macos" AR_aarch64_apple_darwin="$P/bin/llvm-ar"
case "$CASE" in
  nosys) unset TARGET_SYS ;;
  darwin) export TARGET_SYS=Darwin ;;
  hrt) export TARGET_SYS=Darwin CFLAGS_aarch64_apple_darwin=-DLUAJIT_ENABLE_OSX_HRT ;;
  hrt2) export TARGET_SYS=Darwin CFLAGS_aarch64_apple_darwin="-DLUAJIT_ENABLE_OSX_HRT -Wno-return-mismatch" ;;
esac
cd "$P/ljx"
LOG="$P/out/ljx-$CASE.log"
timeout 900 cargo check --target aarch64-apple-darwin >"$LOG" 2>&1
echo "case=$CASE rc=$?"
LIB=$(find "$CARGO_TARGET_DIR" -name libluajit.a | head -1)
if [[ -n "$LIB" ]]; then
  echo "lib: $LIB"
  llvm-nm "$LIB" 2>/dev/null | grep -E 'pthread_jit_write_protect_np|_mprotect$' | sort | uniq -c
fi
grep -E 'error|Error' "$LOG" | head -8
