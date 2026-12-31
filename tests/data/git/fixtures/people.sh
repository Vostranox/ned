#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# The repository of the log's and the commit's `-A`, in "$1/people": three
# authors with different numbers of commits, so `git shortlog -n -s -e HEAD` lists them most commits
# first, which is not their alphabetical order: Alice Ash (3), Carol Cho (2), Bob Bell (1). Each commit
# adds a line to `people.txt` naming its author.
set -eu
. "$(dirname "$0")/env.sh"
mkdir -p "$1"
cd "$1"
git init -q -b main people
cd people
commit() {
	export GIT_AUTHOR_NAME="$1" GIT_AUTHOR_EMAIL="$2"
	echo "$3" >> people.txt
	git add people.txt
	tick
	git commit -q -m "$3"
}
commit "Alice Ash" alice@example.invalid "First by Alice"
commit "Bob Bell" bob@example.invalid "Only by Bob"
commit "Carol Cho" carol@example.invalid "First by Carol"
commit "Alice Ash" alice@example.invalid "Second by Alice"
commit "Carol Cho" carol@example.invalid "Second by Carol"
commit "Alice Ash" alice@example.invalid "Third by Alice"
