#!/usr/bin/env bash
# Cross-target `cargo check` of the ned dependency set from Linux.
# Usage: xcheck.sh <rust-triple> [extra cargo args]
# Uses: a private sysroot with the target's rust-std (no ~/.rustup changes) and zig cc for C code.
set -uo pipefail
P="${P:-${TMPDIR:-/tmp}/port}"
T="$1"; shift
U="${T//-/_}"
export CARGO_TARGET_DIR="$P/${XTGT:-target}"
export RUSTFLAGS="--sysroot=$P/sysroot"
export ZIG_GLOBAL_CACHE_DIR="$P/zigcache" ZIG_LOCAL_CACHE_DIR="$P/zigcache-local"
case "$T" in
  aarch64-apple-darwin)   Z=aarch64-macos;  export TARGET_SYS=Darwin MACOSX_DEPLOYMENT_TARGET=11.0 ;;
  x86_64-apple-darwin)    Z=x86_64-macos;   export TARGET_SYS=Darwin MACOSX_DEPLOYMENT_TARGET=10.14 ;;
  x86_64-pc-windows-msvc) Z=x86_64-windows-gnu ;;   # mingw headers as a proxy: no MSVC SDK on Linux
  aarch64-pc-windows-msvc) Z=aarch64-windows-gnu ;;
  x86_64-pc-windows-gnu)  Z=x86_64-windows-gnu ;;
  x86_64-unknown-linux-gnu) Z="" ;;
  *) echo "unknown target $T" >&2; exit 2 ;;
esac
if [[ -n "$Z" ]]; then
  export "CC_${U}=$P/bin/zcc-$Z" "CXX_${U}=$P/bin/zcxx-$Z" "AR_${U}=$P/bin/llvm-ar"
fi
mkdir -p "$P/out"
LOG="$P/out/${XDIR:-xcheck}-$T.log"
cd "$P/${XDIR:-xcheck}"
start=$(date +%s)
timeout 1500 cargo check --keep-going --target "$T" "$@" >"$LOG" 2>&1
rc=$?
end=$(date +%s)
echo "target=$T rc=$rc seconds=$((end-start)) log=$LOG"
grep -E '^error: (could not compile|failed to run custom build command)' "$LOG" | sort | uniq
grep -c '^\s*Checking\|^\s*Compiling' "$LOG" | sed 's/^/units built: /'
