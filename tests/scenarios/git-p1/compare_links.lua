-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git, pointer

-- Staging comparisons reject symlinks because their targets differ from the entries Git tracks.
local t = ned.test
local g = dofile(t.root() .. "/tests/data/git/prompt-at-point.lua")
if t.windows then return end
t.resize(160, 40)

local function compare(command, file)
  g.command(command)
  g.wait(function() return t.lua("return ned.buffer.current().name") == "Minibuf-1" end, "the file prompt")
  t.type(file)
  g.selected(file)
  t.keys "RET"
end

t.file(g.dir .. "/target", "private\n")
t.symlink("target", g.dir .. "/link")
t.symlink("target", g.dir .. "/in-index")
t.file(g.dir .. "/plain", "tracked\n")
t.file(g.dir .. "/folder/inner", "tracked\n")
t.file(g.dir .. "/elsewhere/inner", "private\n")
g.git("add", "link", "in-index", "plain", "folder/inner")
g.git("commit", "-qm", "Links", "--", "link", "in-index", "plain", "folder/inner")
os.remove(g.dir .. "/plain")
t.symlink("target", g.dir .. "/plain")
os.remove(g.dir .. "/folder/inner")
os.remove(g.dir .. "/folder")
t.symlink("elsewhere", g.dir .. "/folder", true)

for _, command in ipairs { "git.compare_stage", "git.compare_unstaged", "git.compare_worktree" } do
  for file, link in pairs { link = "link", plain = "plain", ["folder/inner"] = "folder" } do
    local refusal = link .. " is a symbolic link"
    compare(command, file)
    g.wait(function() return tostring(t.echo()):find(refusal, 1, true) end, command .. " refuses " .. file)
    for _, side in ipairs { " @ index", " @ HEAD" } do
      t.eq(t.buffer(file .. side), nil, "no side of " .. file .. " is left open")
    end
  end
end

assert(os.remove(g.dir .. "/in-index"))
t.file(g.dir .. "/in-index", "plain file\n")
compare("git.compare_stage", "in-index")
g.wait(function() return tostring(t.echo()):find("in-index is a symbolic link", 1, true) end, "the index mode")
t.eq(t.buffer("in-index @ index"), nil)

g.git("add", "target")
t.open(g.dir .. "/link")
compare("git.compare_stage", "target")
local side = "target @ index"
g.wait(function() return t.buffer(side) == "private\n" end, "the target is compared")
t.file(g.dir .. "/other", "fresh\n")
local oid = g.git("hash-object", "-w", "--no-filters", "other")
g.git("update-index", "--cacheinfo", "100644," .. oid .. ",target")
local frame = t.lua "return ned.frame.current().id"
t.ext("pointer", "focus", frame, false)
t.ext("pointer", "focus", frame, true)
g.wait(function() return t.buffer(side) == "fresh\n" end, "the refresh reads the target's entry")
t.lua [[ ned.buffer.get("target @ index"):insert(0, "edit\n") ]]
g.wait(function() return g.git("show", ":target") == "edit\nfresh" end, "the edit stages the target")
t.eq(g.git("show", ":link"), "target", "the link remains a link")
