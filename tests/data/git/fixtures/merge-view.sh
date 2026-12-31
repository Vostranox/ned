#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# A diff3 merge stopped on two separate conflicts in a.txt.
set -eu
. "$(dirname "$0")/env.sh"
mkdir -p "$1/merge-view"
cd "$1/merge-view"
git init -q --template= -b main
seq 1 8 | sed 's/^/line /' > a.txt
echo "pass" > b.py
git add a.txt b.py
git commit -qm Base

# Save the first version on topic, then amend main to give the two commits the same parent.
edit '2s/$/ on topic/; 6s/$/ on topic/' a.txt
git commit -qam Topic
git branch topic
edit 's/ on topic$/ on main/' a.txt
git commit --amend -qam Main

status=0
git merge --no-edit topic || status=$?
if [ "$status" -ne 1 ]; then
    echo "Expected a merge conflict, git merge exited with $status" >&2
    exit 1
fi
