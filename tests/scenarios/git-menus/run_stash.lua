-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
t.lua [[ require("ned.git.menus")["git.stash"].detail = 7 ]]
r.git("config", "diff.noprefix", "true")
r.write(".git/info/exclude", "local-only\n")
r.write("local-only", "ignored\n")
r.write("a.txt", "staged\n")
r.write("note", "saved\n")
r.open()
r.run "git.status_dwim"
r.idle()

t.keys "! !"
r.idle()
t.type "add -- '*.txt'"
t.keys "RET"
r.idle()
t.eq(r.git("diff", "--cached", "--name-only"), "a.txt", "Run expands a path pattern")

t.keys "! !"
r.idle()
t.type "diff --cached -- a.txt"
t.keys "RET"
r.idle()
t.keys "$"
r.idle()
local log = t.buffer("process: repo")
t.ok(log:find("diff --git a.txt a.txt", 1, true), log)
t.keys "q"
r.idle()

for _, pair in ipairs { { "a", "local-only" }, { "u", "note" } } do
  t.keys("z P - " .. pair[1] .. " - -")
  r.idle()
  t.type(pair[2])
  r.eventually(function()
    return t.lua [[local s = ned.picker.session() return s and s.current]] == pair[2]
  end, pair[2] .. " is a stash candidate")
  t.keys "C-g C-q"
  r.idle()
end

local tree = "refs/wip/wtree/refs/heads/main"
t.keys "z - u r"
r.idle()
t.eq(r.git("show", tree .. ":note"), "saved")
t.eq(r.git("ls-files", "note"), "")
t.keys "z r"
r.idle()
t.eq(r.git("ls-tree", tree, "--", "note"), "", "the previous snapshot does not track the extra file")

t.lua "ned.view.current():set_selections({0})"
t.keys "z - u P - -"
r.shows("Limit to files")
t.type "note"
r.eventually(function() return t.lua "local s = ned.picker.session(); return s and s.current == 'note'" end,
  "the file picker includes untracked paths")
t.keys "RET"
r.idle()
t.keys "C-q"
r.idle()
t.keys "z - u P - a - u - k P"
r.idle()
t.eq(r.git("status", "--porcelain"), "M  a.txt", "keep the index and remove the saved untracked file")
t.eq(r.git("show", "stash^3:note"), "saved")
t.eq(r.read("local-only"), "ignored\n")

-- A replacement for a staged deletion is untracked even while HEAD has the old file.
r.write(".git/info/exclude", "local-only\nb.txt\n")
r.git("rm", "b.txt")
t.keys "z r"
r.idle()
t.eq(r.git("ls-tree", tree, "--", "b.txt"), "")
r.write("b.txt", "private\n")
for _, keys in ipairs { "z r", "z - u r" } do
  t.keys(keys)
  r.idle()
  t.eq(r.git("ls-tree", tree, "--", "b.txt"), "", keys)
end
t.keys "z - a r"
r.idle()
t.eq(r.git("show", tree .. ":b.txt"), "private")
t.lua "ned.opt.git.wip_mode = true"
r.write("a.txt", "another edit\n")
t.keys "g"
r.idle()
t.keys "S"
r.shows "Stage all changes?"
t.keys "y"
r.eventually(function() return r.git("show", tree .. ":a.txt") == "another edit" end, "automatic WIP save")
t.eq(r.git("ls-tree", tree, "--", "b.txt"), "", "autosave excludes the ignored replacement")
t.eq(r.git("ls-files", "b.txt"), "")
t.eq(r.read("b.txt"), "private\n")
