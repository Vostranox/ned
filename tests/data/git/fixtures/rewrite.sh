#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# The demo's main history, stash and uncommitted changes in one local repository.
set -eu
. "$(dirname "$0")/env.sh"
. "$here/fixtures/demo-files.sh"
git init -q --template= -b main "$1/rewrite"
cd "$1/rewrite"
base_history
add_helper
stash_readme
worktree_changes
