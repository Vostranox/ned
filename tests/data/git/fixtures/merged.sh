#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# A clean merge with one new file on each branch for the one-commit rebase commands.
set -eu
. "$(dirname "$0")/env.sh"
. "$here/fixtures/demo-files.sh"
mkdir -p "$1/merged"
cd "$1/merged"
git init -q -b main
initial_commit

# Keep side.txt in the index while committing only main.txt on the first parent.
# The index then holds the union of the two trees without a checkout or a merge driver.
echo side > side.txt
git add side.txt
tree=$(git write-tree)
tick
side=$(git commit-tree "$tree" -p HEAD -m "Z on side")
git branch side "$side"
echo main > main.txt
git add main.txt
tick
git commit -qm "X on main" -- main.txt
tree=$(git write-tree)
tick
merge=$(git commit-tree "$tree" -p main -p side -m "Merge branch 'side'")
git update-ref refs/heads/main "$merge"
