-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.write("draft", "keep\n")
r.git("add", "-N", "draft")
-- Replace the intent with a real staged empty file without touching the working copy.
r.wrap [[
case " $* " in
  *" update-ref --create-reflog "*" refs/stash "*)
    unset GIT_INDEX_FILE
    git update-index --force-remove -- draft
    git update-index --add --cacheinfo "100644,$(git hash-object -w --stdin </dev/null),draft" ;;
esac
]]
r.open()
r.run "git.stash_both"
r.answer("Stash message", "concurrent add")
r.echoes "Clean-up stopped: draft"
r.idle()
t.eq(r.git("diff", "--cached", "--name-only"), "draft")
t.eq(r.git("show", ":draft"), "")
t.eq(r.read("draft"), "keep\n")
