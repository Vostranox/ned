#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# The demo's two revisions of src/lib.rs and dirty worktree, without building a remote or a stash.
set -eu
. "$(dirname "$0")/env.sh"
. "$here/fixtures/demo-files.sh"
mkdir -p "$1/changes"
cd "$1/changes"
git init -q -b main
initial_commit
add_helper
worktree_changes
