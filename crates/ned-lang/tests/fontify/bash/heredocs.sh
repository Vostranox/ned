# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox

cat <<EOF2
heredoc with "quotes" and 'apostrophes' # not a comment
EOF2
cat <<'RAW'
$not expanded
RAW
echo done # comment
