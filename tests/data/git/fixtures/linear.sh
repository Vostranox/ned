#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# A clean checkout of demo's main branch for local merges and rebases.
set -eu
. "$(dirname "$0")/env.sh"
. "$here/fixtures/demo-files.sh"
mkdir -p "$1"
cd "$1"
git init -q --template= -b main linear
cd linear
mkdir -p .git/hooks .git/info
base_history
# Keep main's commit IDs identical by reserving the dates of the feature and upstream commits.
tick
tick
add_helper
