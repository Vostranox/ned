#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox
#
# Records the `compile-ui` oracle: Emacs' compilation buffers (header, output, footer) and mode lines for
# the cases of cases.json, with HOME redirected to a scratch directory (never ~/.emacs.d) and `emacs -Q`.
# Usage: scripts/record.sh SCRATCH-DIR   (run from tests/data/compile-ui/)
set -eu
S=$1
home=$S/home
rm -rf "$home"
mkdir -p "$home/proj/sub" "$home/q\"x\\y" "$S/out"
TZ='CET-1CEST,M3.5.0,M10.5.0/3' SHELL=/bin/sh HOME=$home \
  emacs -Q --batch --eval '(setq native-comp-jit-compilation nil)' -l scripts/record.el cases.json "$S/out"
