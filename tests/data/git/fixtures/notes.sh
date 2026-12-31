#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# A clean worktree with one tracked file for edits against HEAD.
set -eu
. "$(dirname "$0")/env.sh"
mkdir -p "$1/notes"
cd "$1/notes"
git init -q -b main
printf 'alpha\nbeta\ngamma\n' > notes.txt
git add notes.txt
git commit -q -m "Notes"
