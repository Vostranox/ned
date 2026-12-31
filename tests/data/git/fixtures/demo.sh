#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# The demo repository (the oracle's mkfixture.sh with fixed dates), in "$1": `demo` with a
# bare `origin.git`, a clone `other` that pushed one commit `demo` has fetched but not merged, one
# unpushed commit, a tag two commits back, a stash, a staged and an unstaged change of `b.py`, two
# unstaged hunks in `a.txt`, an untracked file and an untracked directory.
set -eu
. "$(dirname "$0")/env.sh"
. "$here/fixtures/demo-files.sh"
finish_demo() {
	if [ "${1-}" != --clean ]; then
		worktree_changes
	fi
}
mkdir -p "$1"
cd "$1"
# The runner owns the seed for this run. Copy the repositories without hard links and
# refresh the copied index's file metadata before adding the staged and unstaged changes.
seed=${NED_TEST_GIT_DEMO-}
if [ -n "$seed" ] && [ -d "$seed" ]; then
	cp -R "$seed/demo" "$seed/origin.git" "$seed/other" .
	cd demo
	git update-index --refresh
	finish_demo "${3-}"
	exit 0
fi
# Avoid copying the host's template tree three times per demo. Tests install
# their own hooks, attributes and excludes in the working repository.
git init -q --template= --bare origin.git
git init -q --template= -b main demo
cd demo
mkdir -p .git/hooks .git/info
base_history
git remote add origin ../origin.git
git push -q -u origin main
feature_branch
git push -q origin feature/x
git checkout -q main
cd ..
git clone -q --template= origin.git other
cd other
# Keep the clone's remote inside each copy.
git remote set-url origin ../origin.git
echo "upstream change" >> README.md
tick
git commit -q -a -m "Upstream change"
git push -q
cd ../demo
git fetch -q
add_helper
stash_readme
if [ -n "$seed" ]; then
	mkdir "$seed.tmp-$$"
	(cd .. && cp -R demo origin.git other "$seed.tmp-$$")
	mv "$seed.tmp-$$" "$seed"
fi
finish_demo "${3-}"
