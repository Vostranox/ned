#!/usr/bin/env bash
# Private headless sway: run the harness window, inject keys with vkbd, screenshot with grim.
#   nested.sh OUTDIR STEPS -- win-args...
# STEPS: comma list of  sleep:SECONDS | keys:SCRIPTFILE | shot:NAME
set -u
out=$1; steps=$2; shift 3
TG="${TG:-${TMPDIR:-/tmp}/term-gap}"
dir=$(mktemp -d "$TG/sway.XXXXXX")
cat > "$dir/config" <<CFG
output HEADLESS-1 resolution ${OUTRES:-1280x800} scale 1
default_border none
xwayland disable
CFG
before=$(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$' | sort || true)
WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WAYLAND_DISPLAY= DISPLAY= timeout 90 sway -c "$dir/config" >"$dir/sway.log" 2>&1 &
sway_pid=$!
cleanup() { kill $sway_pid 2>/dev/null; wait $sway_pid 2>/dev/null; rm -rf "$dir"; }
trap cleanup EXIT
sock=""
for _ in $(seq 50); do
  sleep 0.1
  after=$(ls "$XDG_RUNTIME_DIR" | grep -E '^wayland-[0-9]+$' | sort || true)
  sock=$(comm -13 <(echo "$before") <(echo "$after") | head -1)
  [ -n "$sock" ] && break
done
[ -n "$sock" ] || { echo "sway did not start"; cat "$dir/sway.log"; exit 1; }
echo "nested sway on $sock"
WAYLAND_DISPLAY=$sock TG=$TG timeout 80 "$TG/ws/target/release/win" "$@" &
app=$!
IFS=',' read -ra S <<< "$steps"
for st in "${S[@]}"; do
  cmd=${st%%:*}; arg=${st#*:}
  case $cmd in
    sleep) sleep "$arg" ;;
    keys) WAYLAND_DISPLAY=$sock timeout 30 "$TG/ws/target/release/vkbd" "$arg" ;;
    shot) WAYLAND_DISPLAY=$sock grim "$out/$arg.png" && echo "shot $arg" ;;
  esac
done
wait $app
echo "app exit $?"
