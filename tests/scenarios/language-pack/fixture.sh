#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# Fixed dates give identical grammar sources the same commit ID.
set -eu
root=$1
dir=$2
mkdir -p "$dir/repos"
GIT_CEILING_DIRECTORIES=$dir/repos
GIT_AUTHOR_DATE=2026-11-10T00:00:00Z
GIT_COMMITTER_DATE=2026-11-10T00:00:00Z
export GIT_CEILING_DIRECTORIES GIT_AUTHOR_DATE GIT_COMMITTER_DATE
repo=$dir/repos/teal
if [ ! -d "$repo/.git" ]; then
    scratch=$(mktemp -d "$dir/repos/.teal.XXXXXX")
    cp -R "$root/tests/scenarios/language-pack/grammars/teal/." "$scratch/"
    git -C "$scratch" init --quiet
    git -C "$scratch" add --all
    git -C "$scratch" -c user.name=ned -c user.email=ned@invalid commit --quiet -m teal
    mv "$scratch" "$repo" 2>/dev/null || rm -rf "$scratch"
fi
echo "teal file://$repo $(git -C "$repo" rev-parse HEAD)"
