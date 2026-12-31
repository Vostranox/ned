#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# Independent histories on main, both without an upstream.
set -eu
. "$(dirname "$0")/env.sh"
root=$1/reshelve-autosquash

make_history() (
	git init -q -b main "$root/$1"
	cd "$root/$1"
	shift
	printf 'A\n' > f.txt
	git add f.txt
	git commit -qm A
	for subject in "$@"; do
		printf '%s\n' "$subject" > f.txt
		tick
		git commit -qam "$subject"
	done
)

make_history shelf B C
make_history squash x 'fixup! x'
