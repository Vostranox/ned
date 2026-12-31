#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# The demo's index and worktree changes in a single local repository.
set -eu
. "$(dirname "$0")/env.sh"
. "$here/fixtures/demo-files.sh"
mkdir -p "$1/staging"
cd "$1/staging"
git init -q -b main
initial_commit
worktree_changes
