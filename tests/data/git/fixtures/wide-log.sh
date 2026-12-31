#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# Thirty concurrent topics above two merges of the same pair of branches in opposite directions.
set -eu
. "$(dirname "$0")/env.sh"
mkdir -p "$1/wide-log"
cd "$1/wide-log"
git init -q -b main
echo "Integration work" > README.md
git add README.md
git commit -qm "Start integration"
tree=$(git rev-parse 'HEAD^{tree}')
left=$(git commit-tree "$tree" -p HEAD -m "Start parser")
right=$(git commit-tree "$tree" -p HEAD -m "Start reader")
parser=$(git commit-tree "$tree" -p "$left" -p "$right" -m "Merge reader into parser")
reader=$(git commit-tree "$tree" -p "$right" -p "$left" -m "Merge parser into reader")
set --
for i in $(seq 1 30); do
    tick
    if [ $((i % 2)) = 0 ]; then base=$parser; else base=$reader; fi
    topic=$(git commit-tree "$tree" -p "$base" -m "Complete topic $i")
    git update-ref "refs/heads/topic-$i" "$topic"
    set -- "$@" -p "$topic"
done
tick
merge=$(git commit-tree "$tree" "$@" -m "Integrate all topics")
tick
release=$(git commit-tree "$tree" -p "$merge" -m "Publish integration")
git update-ref refs/heads/main "$release"
