#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# Records the Lisp indentation oracles: each dialect's input indented by `indent-region` in batch
# Emacs, and prints the indent tables runtime/languages/{elisp,commonlisp,scheme}/indent.lua carry. Run
# from the repository root; HOME points at an empty scratch directory, so no init file or package is read.
#
#   sh tests/data/oracles/lisp-indent/record.sh            # writes <dialect>/expected.*
#   sh tests/data/oracles/lisp-indent/record.sh tables     # prints the three tables
set -eu
here=$(dirname "$0")
emacs=${EMACS:-emacs}
home=$(mktemp -d)
trap 'rm -rf "$home"' EXIT
if [ "${1:-}" = tables ]; then
    for style in elisp common-lisp scheme; do
        HOME=$home "$emacs" -Q --batch -l "$here/tables.el" "$style" </dev/null
    done
    exit 0
fi
for entry in elisp:emacs-lisp-mode:el commonlisp:lisp-mode:lisp scheme:scheme-mode:scm; do
    dialect=${entry%%:*}
    rest=${entry#*:}
    mode=${rest%%:*}
    ext=${rest#*:}
    HOME=$home "$emacs" -Q --batch -l "$here/indent.el" "$mode" \
        "$here/$dialect/input.$ext" "$here/$dialect/expected.$ext" </dev/null
done
