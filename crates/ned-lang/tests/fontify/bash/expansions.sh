# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox

echo "value: $HOME and ${PATH:-/bin} and $(date '+%F')"
echo 'single $not expanded'
x=$(( 1 + 2 )) # a comment
echo "it's" # an apostrophe inside double quotes
