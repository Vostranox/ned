-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: git

-- Staged hunks and saved patches use the original bytes even with a textconv driver configured.
local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
t.lua(("ned.opt.project.trusted_dirs = { %q }"):format(g.dir))
local function write(text)
  local f = assert(io.open(g.dir .. "/case.txt", "wb"))
  f:write(text)
  f:close()
end
write("old\n")
g.git("add", "case.txt")
g.git("commit", "-qm", "Add case", "--", "case.txt")
g.git("config", "diff.lower.textconv", "tr A-Z a-z <")
t.file(g.dir .. "/.gitattributes", "case.txt diff=lower\n")
write("UPPER\n")
g.command("git.status")
local status = "demo"

local function unfold(heading, shown)
  g.point(status, heading)
  if not t.buffer(status):find(shown, 1, true) then t.keys "TAB" end
  g.point(status, shown)
end
unfold("Unstaged changes (", "modified   case.txt")
unfold("modified   case.txt", "UPPER")
g.command("git.stage")
g.wait(function() return t.git.git(g.dir, "show", ":case.txt").stdout ~= "old\n" end, "the hunk is staged")
t.eq(t.git.git(g.dir, "show", ":case.txt").stdout, "UPPER\n", "the index holds the file's text")
g.git("diff", "--quiet", "--", "case.txt")

-- The index can change before the status view finishes replacing the staged section.
t.ok(t.git.wait(20000), "the status refresh after staging")
g.git("commit", "-qm", "Shout", "--", "case.txt")
write("old\n")
g.git("commit", "-qam", "Whisper")
t.ok(t.git.wait(20000), "the repository after both commits")
g.command("git.show_commit")
g.wait(function() return t.lua("return ned.buffer.current().name"):find("Minibuf", 1, true) end, "the revision prompt")
t.type(g.git("rev-parse", "HEAD~1"))
t.keys "RET"
g.point("revision: demo", "Shout")
g.point("revision: demo", "+UPPER")
g.git("config", "--unset", "diff.lower.textconv")
t.file(g.dir .. "/.gitattributes", "case.txt diff=plain\n")
g.command("git.apply")
g.wait(function()
  local file = assert(io.open(g.dir .. "/case.txt", "rb"))
  local text = file:read("a")
  file:close()
  return text == "UPPER\n"
end, "the displayed hunk applies the file's own bytes")
g.git("config", "diff.lower.textconv", "tr A-Z a-z <")
t.file(g.dir .. "/.gitattributes", "case.txt diff=lower\n")

g.command("git.patch_save")
g.wait(function() return t.lua("return ned.buffer.current().name"):find("Minibuf", 1, true) end, "the file prompt")
t.type "shout.patch"
t.keys "RET"
g.wait(function()
  local patch = io.open(g.dir .. "/shout.patch", "rb")
  local text = patch and patch:read("a") or ""
  if patch then patch:close() end
  return text:find("+UPPER", 1, true)
end, "the patch holds the file's text")
