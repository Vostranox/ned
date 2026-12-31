-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: api, git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.open()
for _, combined in ipairs { false, true } do
  if combined then t.ok(t.api.start().edit) end
  local edit = combined and "Second edit" or "First edit"
  r.write("a.txt", edit .. "\n")
  r.git("add", "a.txt")
  r.run "git.commit"
  r.idle()
  t.keys "- c"
  r.idle()
  t.type "HEAD"
  t.keys "M-RET"
  r.idle()
  t.keys "S"
  r.shows "Base"
  r.idle()
  t.keys "."
  t.eq(t.api.wait_session(20000), "COMMIT_EDITMSG")
  t.eq(r.read(".git/rebase-merge/head-name") ~= nil, combined, "which message is edited")
  t.lua(('ned.buffer.current():insert(0, %q)'):format(edit .. "\n\n"))
  t.keys "C-c C-c"
  r.idle()
  t.eq(#t.api.sessions(), 0, "only one editor")
  t.eq(r.git("rev-list", "--count", "HEAD"), "1")
  t.eq(r.git("show", "HEAD:a.txt"), edit)
  t.ok(r.git("log", "-1", "--format=%B"):find(edit, 1, true))
end
