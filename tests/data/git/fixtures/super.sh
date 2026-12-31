#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# A superproject with one populated submodule on main at v1.
set -eu
. "$(dirname "$0")/env.sh"
mkdir -p "$1"
cd "$1"
for name in sub super; do
	git init -q --template= -b main "$name"
	echo "$name" > "$name/README"
	git -C "$name" add README
	git -C "$name" commit -q -m "Create $name"
done
git -C sub tag v1
git -C super -c protocol.file.allow=always submodule add -q ../sub sub
# Keep file mtimes older than the index so upkeep doesn't trigger a second refresh.
touch -t 200101010000 super/README super/.gitmodules
git -C super add README .gitmodules
git -C super commit -q -m "Add sub"
