#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# Fixed dates give identical grammar sources the same commit ID.
set -eu
root=$1
dir=$2
shift 2
mkdir -p "$dir/repos"
GIT_CEILING_DIRECTORIES=$dir/repos
GIT_AUTHOR_DATE=2026-11-02T00:00:00Z
GIT_COMMITTER_DATE=2026-11-02T00:00:00Z
export GIT_CEILING_DIRECTORIES GIT_AUTHOR_DATE GIT_COMMITTER_DATE
for name do
    repo=$dir/repos/$name
    if [ ! -d "$repo/.git" ]; then
        scratch=$(mktemp -d "$dir/repos/.$name.XXXXXX")
        source=$root/tests/data/grammars/$name
        [ -d "$source" ] || source=$root/vendor/grammars/$name
        cp -R "$source/." "$scratch/"
        git -C "$scratch" init --quiet
        git -C "$scratch" add --all
        git -C "$scratch" -c user.name=ned -c user.email=ned@invalid commit --quiet -m "$name"
        mv "$scratch" "$repo" 2>/dev/null || rm -rf "$scratch"
    fi
    echo "$name file://$repo $(git -C "$repo" rev-parse HEAD)"
done
