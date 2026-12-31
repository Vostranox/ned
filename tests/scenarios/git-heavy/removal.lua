-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc
-- Submodule removal preserves leftover files even when deinit reports success.

local t = ned.test
local h = dofile(t.root() .. "/tests/scenarios/git-heavy/support/driver.lua")
h.git("submodule", "update", "-q", "--init", "--recursive")
-- On Windows Git can remove the .git marker and return success despite a file held open.
local wrapper = t.file("blocked-checkout", [[
case " $* " in
  *" submodule deinit "*)
    printf 'held open\n' > modules/dep4/locked.txt || exit 1
    printf 'warning: could not remove modules/dep4/locked.txt\n' >&2
    ;;
esac
]])
t.lua(("ned.opt.git.program = %q"):format(t.proc.script(wrapper, "after_git")))
h.status()
h.press "' - a k"
h.shows("Remove 8 modules?")
h.press "y"
h.wait(function()
  local messages = t.buffer("Messages") or ""
  return messages:find("modules/dep4 (files remain", 1, true)
    and messages:find("modules/dep3 (unpopulated, still tracked)", 1, true)
    and messages:find("modules/dep5 (unpopulated, still tracked)", 1, true)
end, "report the blocked middle checkout before git rm")
t.eq(h.bytes("modules/dep4/locked.txt"), "held open\n")
t.ok(t.git.git(h.dir, "rev-parse", "--resolve-git-dir", "modules/dep4/.git").code ~= 0)
t.eq(h.rev(":modules/dep4"), h.rev("HEAD:modules/dep4"))
t.eq(h.git("diff", "--cached", "--name-only"), "")
