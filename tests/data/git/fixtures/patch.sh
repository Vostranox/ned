#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# The repository of the patch goldens, in "$1/patch": one commit, then changes of every
# shape magit builds patches from. Unstaged: three hunks (`hunks.txt`, 03's example), the measured
# region (`region.txt`), a mode change with a content change (`script.sh`), a deletion (`gone.txt`), a
# file that gains its final newline (`last.txt`), a name with a space, an intent-to-add file
# (`ita.txt`). Staged: a rename with a change (`old.txt` → `new name.txt`).
set -eu
. "$(dirname "$0")/env.sh"
mkdir -p "$1"
cd "$1"
git init -q -b main patch
cd patch
seq 1 30 | sed 's/^/line /' > hunks.txt
seq 1 6 | sed 's/^/line /' > region.txt
printf '#!/bin/sh\necho one\n' > script.sh
seq 1 5 | sed 's/^/old /' > old.txt
echo bye > gone.txt
printf 'no newline' > last.txt
printf 'a\nb\nc\n' > "space name.txt"
git add .
git commit -q -m "Base"
awk '{ print } NR == 4 || NR == 12 || NR == 20 { print "inserted" }' hunks.txt > hunks.tmp
mv hunks.tmp hunks.txt
edit 's/^line 3$/line 3 changed/' region.txt
chmod +x script.sh
echo two >> script.sh
git mv old.txt "new name.txt"
edit 's/^old 3$/new 3/' "new name.txt"
git add "new name.txt"
rm gone.txt
printf 'no newline\n' > last.txt
printf 'a\nB\nc\n' > "space name.txt"
printf 'one\ntwo\n' > ita.txt
git add -N ita.txt
printf 'fresh 1\nfresh 2\n' > added.txt
git add added.txt
