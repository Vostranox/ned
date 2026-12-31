#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# The demo's diverging local branches with a clean worktree.
set -eu
. "$(dirname "$0")/env.sh"
. "$here/fixtures/demo-files.sh"
mkdir -p "$1/branches"
cd "$1/branches"
git init -q -b main
base_history
feature_branch
git checkout -q main
add_helper
