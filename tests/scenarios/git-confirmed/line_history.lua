-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, proc

-- Another writer inserts a line after point was read and before the mapping diff.
local t = ned.test
t.lua [[ ned.opt.git.diff_text = "git" ]]
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
t.resize(110, 34)
r.wrap [[
case " $* " in
  *" rev-parse --verify --quiet HEAD^{commit} "*)
    if test -f "$0.armed"; then
      rm "$0.armed"
      printf 'later\nfirst\na\n' >a.txt
    fi ;;
esac
]]
r.write("a.txt", "first\na\n")
r.open()
r.run "git.diff_unstaged"
r.eventually(function()
  local at = (t.buffer("diff: repo") or ""):find("\n a\n", 1, true)
  if not at or t.lua "return ned.buffer.current().name" ~= "diff: repo" then return false end
  t.lua(("ned.view.current():set_selections({%d})"):format(at))
  return true
end, "the original second line is displayed")
r.idle()
t.file("wrapped-git.armed", "")
r.run "git.log_line"
r.echoes "a.txt changed since it was shown"
t.eq(r.read("a.txt"), "later\nfirst\na\n")
