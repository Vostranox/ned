# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# Sourced by every git fixture: an isolated configuration and fixed identities and dates, so a fixture
# gives the same commits (and object ids) on every machine. `tick` advances the clock by a minute.

here=$(cd "$(dirname "$0")/.." && pwd)
export GIT_CONFIG_GLOBAL="$here/gitconfig" GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME="Research Bot" GIT_AUTHOR_EMAIL=research@example.invalid
export GIT_COMMITTER_NAME="Research Bot" GIT_COMMITTER_EMAIL=research@example.invalid
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_EDITOR GIT_SEQUENCE_EDITOR

# Reserve the original stdout for the harness's per-step deadline. Keep it available inside
# command substitutions such as tree=$(git rev-parse HEAD^{tree}) without changing their results.
progress() { :; }
if [ "${2-}" = --progress ]; then
	exec 3>&1 1>&2
	progress() { printf '%s\n' "$*" >&3; }
	git() {
		progress git "$@"
		command git "$@"
	}
fi

minute=0
tick() {
	minute=$((minute + 1))
	stamp=$(printf '2026-01-01T10:%02d:00+0900' "$minute")
	export GIT_AUTHOR_DATE="$stamp" GIT_COMMITTER_DATE="$stamp"
}
tick

# `sed -i` differs between GNU and BSD: edit through a temporary file.
edit() {
	sed "$1" "$2" > "$2.tmp" && mv "$2.tmp" "$2"
}
