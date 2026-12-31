# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox

set -eo pipefail
tag="$1"
# A missing tag is fine for a dispatch. A failed lookup must stop the run.
refs="$(git ls-remote origin "refs/tags/$tag" "refs/tags/$tag^{}")"
# For annotated tags the peeled commit comes last.
tagged="$(tail -n 1 <<< "$refs" | cut -f 1)"
if [[ -n "$tagged" && "$tagged" != "$GITHUB_SHA" ]]; then
  echo "::error::The tag $tag names $tagged, not this commit $GITHUB_SHA; dispatch the" \
    "release on the tag, or release a new version."
  exit 1
fi
