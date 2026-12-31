#!/bin/bash
# usage: W=<work dir> R=<runtime dir> run.sh probe.el [timeout_secs]
# Runs one probe in GUI Emacs on the Xwayland display of a private headless sway (pixman renderer); the
# probe writes its dump and grim shots of the headless output into W, which gets this directory's *.el
# files and must hold W/emacsd, a copy of the configuration (PROVENANCE.toml's pin), and for probe4.el
# the project W/sample/panes; HOME is W/home. R is the private XDG_RUNTIME_DIR, short because a socket
# path must fit 108 bytes. Nothing reaches the user's session: the environment is emptied and every
# display variable points at the private compositor.
set -u
: "${W:?W must name the work directory}" "${R:?R must name a short private runtime directory}"
PROBE=$1; T=${2:-240}
mkdir -p "$W/shots" "$W/home" "$R"; chmod 700 "$R"
cp -r "$(dirname "$0")"/*.el "$W/"
sed "s#/tmp/claude-1000/ndl/display#$R/display#" "$(dirname "$0")/sway.conf" > "$W/sway.conf"
rm -f "$R/display" "$R"/wayland-* 2>/dev/null
env -i HOME="$W/home" PATH="$PATH" LANG=en_US.UTF-8 XDG_RUNTIME_DIR="$R" \
    WLR_BACKENDS=headless WLR_RENDERER=pixman WLR_LIBINPUT_NO_DEVICES=1 \
    timeout $((T+30)) sway -c "$W/sway.conf" > "$W/sway.log" 2>&1 &
SWAY=$!
for i in $(seq 1 100); do [ -s "$R/display" ] && break; sleep 0.1; done
WL=$(ls "$R" | grep -m1 '^wayland-[0-9]*$')
if [ -z "$WL" ] || [ ! -s "$R/display" ]; then echo "the private sway did not start"; kill $SWAY 2>/dev/null; exit 1; fi
echo "display=$(cat "$R/display") wayland=$WL"
env -i HOME="$W/home" PATH="$PATH" LANG=en_US.UTF-8 XDG_RUNTIME_DIR="$R" WAYLAND_DISPLAY="$WL" \
    DISPLAY="$(cat "$R/display")" GDK_BACKEND=x11 _ZO_DATA_DIR="$W/zo" PROBE_DIR="$W" \
    timeout $T emacs --init-directory="$W/emacsd" -l "$W/$PROBE" > "$W/emacs-stdout.log" 2> "$W/emacs-stderr.log"
echo "emacs exit=$?"
kill $SWAY 2>/dev/null; wait $SWAY 2>/dev/null
echo done
