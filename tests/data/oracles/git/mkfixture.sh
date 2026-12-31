#!/usr/bin/env bash
# Recreate the demo repository fixture used by driver.el.
set -e
S="$(cd "$(dirname "$0")" && pwd)"
export GIT_CONFIG_GLOBAL=$S/gitconfig GIT_CONFIG_NOSYSTEM=1
unset GIT_EDITOR
cd "$S/repos"
rm -rf demo demo_wt origin.git other
git init -q --bare origin.git
git init -q demo
cd demo
seq 1 40 | sed 's/^/line /' > a.txt
printf 'def f():\n    return 1\n\n\ndef g():\n    return 2\n' > b.py
mkdir -p src
printf 'fn main() {\n    println!("hi");\n}\n' > src/lib.rs
echo "# Demo" > README.md
git add . && git commit -q -m "Initial commit"
git tag -a v1.0 -m "Release v1.0"
echo "more" >> README.md && git commit -qam "Update readme [docs]"
git remote add origin ../origin.git
git push -q -u origin main 2>&1
git checkout -q -b feature/x
echo "feature" > feat.txt && git add feat.txt && git commit -qm "Add feature file"
git push -q origin feature/x 2>&1
git checkout -q main
cd ..
git clone -q origin.git other
cd other && echo "upstream change" >> README.md && git commit -qam "Upstream change" && git push -q 2>&1
cd ../demo && git fetch -q
printf 'fn helper() {}\n' >> src/lib.rs && git commit -qam "Add helper"
echo "stash me" >> README.md && git stash push -q -m "WIP stash"
sed -i 's/^line 3$/line 3 changed/; s/^line 30$/line 30 changed/' a.txt
sed -i 's/return 1/return 10/' b.py && git add b.py && sed -i 's/return 2/return 20/' b.py
echo "new" > new.txt
mkdir -p tmpdir && echo x > tmpdir/one && echo y > tmpdir/two
git status --short --branch
