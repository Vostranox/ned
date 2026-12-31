#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# One local commit with just the two unstaged hunks in a.txt.
set -eu
. "$(dirname "$0")/env.sh"
. "$here/fixtures/demo-files.sh"
git init -q -b main "$1/hunks"
cd "$1/hunks"
initial_commit
change_a_txt
