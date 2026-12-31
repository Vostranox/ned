-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Conflict checks use the text Git would stage, even with a binary diff driver.
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.git("switch", "-q", "-c", "topic")
r.commit("Topic", { ["a.txt"] = "topic\n" })
r.git("switch", "-q", "main")
r.commit("Main", { ["a.txt"] = "main\n" })
t.eq(t.git.git(r.dir, "merge", "-q", "topic").code, 1)
local stages = r.git("ls-files", "-u")
local text = r.read("a.txt"):gsub("\r\n", "\n")
r.write(".git/info/attributes", "a.txt working-tree-encoding=UTF-16LE-BOM eol=crlf\n")
local function utf16(s)
  return "\255\254" .. s:gsub("\n", "\r\n"):gsub(".", "%0\0")
end
r.write("a.txt", utf16(text))
r.open()
local function decline(keys)
  t.keys(keys)
  r.shows "a.txt still has conflict markers"
  t.keys "n"
  r.idle()
  t.eq(r.git("ls-files", "-u"), stages)
  t.eq(r.read("a.txt"), utf16(text))
end
t.keys "C-x g"
r.idle()
t.keys "M-2"
r.idle()
decline "S"
local at = assert(t.buffer("repo"):find("unmerged   a.txt", 1, true))
t.lua(("ned.view.current():set_selections({%d})"):format(at - 1))
decline "s"
r.write(".git/info/attributes", "a.txt -diff merge=text working-tree-encoding=UTF-16LE-BOM eol=crlf\n")
t.eq(r.git("diff", "--check", "--", "a.txt"), "", "Git skips the binary diff")
decline "c - a c"
t.open(r.dir .. "/a.txt")
decline "M-x git.file_stage RET"
r.run "git.file_stage"
r.shows "a.txt still has conflict markers"
t.keys "y"
r.idle()
t.eq(r.git("ls-files", "-u"), "")
t.eq(r.git("show", ":a.txt"), (text:gsub("%s+$", "")), "yes stages Git's converted text")
