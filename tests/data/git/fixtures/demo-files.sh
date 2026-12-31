# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# Files, commits and worktree changes shared by the Git fixtures.

# Write each version directly so setup between Git commands needs no pipelines
# or temporary files, even for the partly staged file.
write_lines() {
	line=1
	while [ "$line" -le 40 ]; do
		case $line in
			3|30) printf 'line %s%s\n' "$line" "$1" ;;
			*) printf 'line %s\n' "$line" ;;
		esac
		line=$((line + 1))
	done > a.txt
}

write_python() {
	printf 'def f():\n    return %s\n\n\ndef g():\n    return %s\n' "$1" "$2" > b.py
}

# a.txt with lines 3 and 30 changed (the hunk fixtures).
change_a_txt() {
	write_lines " changed"
}

initial_commit() {
	progress "write initial files"
	write_lines ""
	write_python 1 2
	mkdir -p src
	printf 'fn main() {\n    println!("hi");\n}\n' > src/lib.rs
	echo "# Demo" > README.md
	git add .
	git commit -q -m "Initial commit"
}

base_history() {
	initial_commit
	tick
	git tag -a v1.0 -m "Release v1.0"
	echo "more" >> README.md
	tick
	git commit -q -a -m "Update readme [docs]"
}

feature_branch() {
	git checkout -q -b feature/x
	echo "feature" > feat.txt
	git add feat.txt
	tick
	git commit -q -m "Add feature file"
}

add_helper() {
	printf 'fn helper() {}\n' >> src/lib.rs
	tick
	git commit -q -a -m "Add helper"
}

stash_readme() {
	echo "stash me" >> README.md
	tick
	git stash push -q -m "WIP stash"
}

worktree_changes() {
	write_lines " changed"
	write_python 10 2
	git add b.py
	write_python 10 20
	echo "new" > new.txt
	mkdir -p tmpdir
	echo x > tmpdir/one
	echo y > tmpdir/two
}
