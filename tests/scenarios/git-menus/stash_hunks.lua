-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.commit("Add script and notes", { script = "echo old\n", before = "notes\n" })
r.write("a.txt", "staged\n")
r.git("add", "a.txt")
r.git("rm", "b.txt")
r.git("mv", "before", "moved")
r.write("moved", "notes\nx\n")
r.git("add", "moved")
if not t.windows then
  r.write("script", "echo new\n")
  r.git("add", "--chmod=+x", "script")
end
r.write("a.txt", "unstaged\n")
r.write("note", "saved only in the stash\n")
r.git("stash", "push", "-u")
r.open()
r.run "git.status_dwim"
r.idle()
t.keys "z v"
r.idle()
t.keys "RET"
r.idle()

local function point(line)
  local at = assert(t.buffer("stash: repo"):find(line, 1, true)) - 1
  t.lua(("ned.view.current():set_selections({%d})"):format(at))
end

point("rename from before")
r.run "git.apply"
r.idle()
t.eq(r.read("before"), nil)
t.eq(r.read("moved"), "notes\n", "rename without the text edit")
if not t.windows then
  point("old mode 100644")
  r.run "git.apply"
  r.idle()
  t.ok(r.git("diff", "--summary", "--", "script"):find("100644 => 100755", 1, true))
  t.eq(r.read("script"), "echo old\n", "change the mode without the text edit")
end

point("+staged")
t.keys "/"
r.idle()
t.ok(not (t.echo() or ""):find("No hunk", 1, true), t.screen())
t.lua [[
  local text = ned.buffer.current():text()
  local staged = assert(text:find("Staged changes", 1, true))
  local mark = assert(text:find("\n@@", staged, true))
  local head = assert(text:find("\ndeleted ", mark, true))
  ned.view.current():set_selections({{head = head, mark = mark}}, {region = "active"})
]]
r.run "git.apply"
r.idle()
t.eq(r.read("a.txt"), "staged\n", "apply the staged hunk only")
t.eq(r.read("b.txt"), "b\n", "point is on the excluded deletion")

point("+unstaged")
t.keys "<backspace>"
r.idle()
t.ok(t.lua [[
  for _, w in ipairs(ned.window.list()) do
    if w.buffer.read_only and w.buffer:text() == "unstaged\n" then return true end
  end
  return false
]], t.screen())
point("+saved only")
t.keys "RET"
r.idle()
t.eq(t.lua "return ned.buffer.current():text()", "saved only in the stash\n")
t.ok(t.lua "return ned.buffer.current().read_only")
t.eq(r.read("note"), nil)
