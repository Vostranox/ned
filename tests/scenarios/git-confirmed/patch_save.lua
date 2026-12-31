-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
t.lua [[ ned.opt.git.diff_text = "git" ]]
local r = dofile(t.root() .. "/tests/scenarios/git-confirmed/support/repo.lua")
r.commit("Image", { ["image.bin"] = "old\0image" })
r.write("image.bin", "new\0image")
r.write("a.txt", "changed\n")
r.write("mine.patch", "first\n")
r.open()
r.run "git.diff_unstaged"
r.eventually(function()
  return t.lua "return ned.buffer.current().name" == "diff: repo"
    and (t.buffer("diff: repo") or ""):find("+changed", 1, true)
end, "the diff is ready")
local function save()
  r.run "git.patch_save"
  r.answer("Write patch file", "mine.patch")
  r.shows "mine.patch exists; replace it?"
end
save()
t.keys "n"
r.idle()
t.eq(r.read("mine.patch"), "first\n")
save()
r.write("mine.patch", "later\n")
t.keys "y"
r.echoes "changed on disk"
t.eq(r.read("mine.patch"), "later\n")
save()
t.keys "y"
r.eventually(function() return (r.read("mine.patch") or ""):find("+changed", 1, true) end, "confirmed replacement")
t.ok(r.read("mine.patch"):find("GIT binary patch", 1, true), "the saved patch holds the image")
r.git("apply", "--reverse", "--check", "mine.patch")
