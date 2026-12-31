#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# A large checkout with nested modules and paths beyond the Windows default limit.
set -eu
. "${0%/*}/env.sh"
files=3000
modules=8
root=$1/heavy
if [ -e "$root" ]; then
    printf 'Fixture already exists: %s\n' "$root" >&2
    exit 1
fi
export GIT_CONFIG_COUNT=2 GIT_CONFIG_KEY_0=core.longpaths GIT_CONFIG_VALUE_0=true
export GIT_CONFIG_KEY_1=protocol.file.allow GIT_CONFIG_VALUE_1=always
git init -q --bare -b main "$root/origin.git"
cd "$root"
git init -q --bare -b main leaf.git
git init -q --bare -b main parent.git
git init -q -b main "Zoë Test"
# All fast-import data blocks below are ASCII. Paths can be UTF-8.
commit() {
    printf 'commit refs/heads/%s\nmark :%s\ncommitter Research Bot <research@example.invalid> %d +0000\ndata %d\n%s\n' \
        "$1" "$2" "$((1700000000 + $2))" "${#3}" "$3"
}
part=very-long-directory-name
deep="$part/$part/$part/$part/$part/$part/$part/$part/$part/$part/$part"
{
    commit main 1 "Leaf module"
    printf 'M 100644 inline leaf.txt\ndata 5\nleaf\n\nM 100644 inline %s/end.txt\ndata 4\nend\n\n\n' "$deep"
} | git -C leaf.git fast-import --quiet
leaf=$(git -C leaf.git rev-parse HEAD)
{
    commit main 1 "Parent module"
    printf 'M 100644 inline parent.txt\ndata 7\nparent\n\n'
    printf 'M 100644 inline .gitmodules\ndata <<END\n[submodule "inner"]\npath = inner\nurl = ../leaf.git\nEND\n'
    printf 'M 160000 %s inner\n\n' "$leaf"
} | git -C parent.git fast-import --quiet
parent=$(git -C parent.git rev-parse HEAD)

cd "Zoë Test"
git config core.longpaths true
git config core.autocrlf true
git config fetch.recurseSubmodules false
git remote add origin "$(git -C ../origin.git rev-parse --absolute-git-dir)"
{
    printf 'blob\nmark :1\ndata 6\nindex\n\n'
    commit main 2 "Initial tree"
    printf 'M 100644 inline .gitattributes\ndata <<END\n*.txt text eol=crlf\n.gitmodules text eol=crlf\nEND\n'
    printf 'M 100644 inline .gitmodules\ndata <<END\n'
    printf '[submodule "parent"]\npath = "lib space" # checkout\nurl = ../parent.git\n'
    i=1
    while [ "$i" -lt "$modules" ]; do
        printf '[submodule "dep%d"]\npath = modules/dep%d\nurl = ../leaf.git\n' "$i" "$i"
        i=$((i+1))
    done
    printf 'END\nM 160000 %s lib space\n' "$parent"
    i=1
    while [ "$i" -lt "$modules" ]; do
        printf 'M 160000 %s modules/dep%d\n' "$leaf" "$i"
        i=$((i+1))
    done
    printf 'M 100644 :1 %s/end.txt\n' "$deep"
    printf 'M 100644 inline lines.txt\ndata <<END\nfirst\n1\n2\n3\n4\n5\n6\n7\n8\n9\nlast\nEND\n'
    i=0
    while [ "$i" -lt "$files" ]; do
        printf 'M 100644 :1 src/%03d/one/two/three/four/five/six/seven/eight/file-%06d.txt\n' "$((i%100))" "$i"
        i=$((i+1))
    done
    printf '\n'
    printf 'done\n'
} | git fast-import --quiet --done
git reset -q --hard HEAD
git push -q -u origin main
# Absolute checkout URLs live in config so the commit IDs do not depend on the fixture's location.
git config submodule.dep1.url "$(git -C ../leaf.git rev-parse --absolute-git-dir)"
git submodule update -q --init --recursive -- "lib space"
