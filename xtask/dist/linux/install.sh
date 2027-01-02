#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026-2027 Vostranox

# Optional per-user desktop installation from a Linux release archive.
set -eu
CDPATH= cd -- "$(dirname -- "$0")"
case "${HOME-}" in
  /*) ;;
  *) echo "Set HOME to an absolute path." >&2; exit 1 ;;
esac
for file in bin/ned bin/ned-editor bin/ned-edit bin/ned-askpass share/applications/ned.desktop; do
  if [ ! -f "$file" ]; then
    echo "Missing $file. Extract the whole ned archive before installing." >&2
    exit 1
  fi
done
for dir in share/ned share/icons; do
  if [ ! -d "$dir" ]; then
    echo "Missing $dir. Extract the whole ned archive before installing." >&2
    exit 1
  fi
done
if ! command -v update-desktop-database >/dev/null; then
  echo "Install desktop-file-utils for Open With support, or run ./bin/ned directly." >&2
  exit 1
fi

prefix="$HOME/.local"
data="$prefix/share"
case "${XDG_DATA_HOME-}" in /*) data="$XDG_DATA_HOME" ;; esac
mkdir -p "$prefix/bin" "$prefix/share/ned" "$data/icons" "$data/applications"
cp -P --remove-destination bin/ned bin/ned-editor bin/ned-edit bin/ned-askpass "$prefix/bin/"
cp -R --remove-destination share/ned/. "$prefix/share/ned/"
cp -R --remove-destination share/icons/. "$data/icons/"
cp --remove-destination share/applications/ned.desktop "$data/applications/"

# Desktop launchers interpret percent escapes and assignments in Exec.
case "$prefix" in
  *[%=]*) echo "Put $prefix/bin first in your desktop session's PATH and log in again." ;;
  *)
    exe=$(printf '%s' "$prefix/bin/ned" |
      sed -z 's/[\\"`$]/\\&/g; s/\\/\\\\/g; s/\n/\\n/g; s/[\\&|]/\\&/g')
    sed -i "s|^Exec=ned |Exec=\"$exe\" |" "$data/applications/ned.desktop"
    ;;
esac
update-desktop-database "$data/applications"
echo "Installed ned in $prefix/bin."
