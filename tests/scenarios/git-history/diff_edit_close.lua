-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2027 Vostranox
-- ext: git

-- Generic list commands must finish a Git edit just like the diff commands.
local t = ned.test
t.scheme "emacs"
local dir = t.git.fixture("demo")
local diff = "diff: demo"
t.open(dir .. "/a.txt")
t.ok(t.git.wait(20000))
t.keys "M-x git.diff_unstaged RET"
t.ok(t.git.wait(20000))

local function point(row)
  local _, at = t.buffer(diff):find("\n+" .. row .. "\n", 1, true)
  t.ok(at, t.buffer(diff))
  t.lua(("ned.view.current():set_selections({%d})"):format(at - 1))
end

local function edit(row, suffix)
  point(row)
  t.keys "C-x C-q"
  t.settle()
  t.eq(t.lua "return ned.buffer.current().read_only", false)
  t.type(suffix)
  t.settle()
  t.ok(t.buffer("a.txt"):find(row .. suffix .. "\n", 1, true), t.buffer("a.txt"))
end

local row = "line 3 changed"
local original = t.buffer("a.txt")
edit(row, " briefly")
t.keys "M-x list.edit_abort RET"
t.settle()
t.eq(t.buffer("a.txt"), original)
t.eq(t.lua "return ned.buffer.current().read_only", true)

edit(row, " saved")
t.keys "M-x list.edit_commit RET"
t.ok(t.git.wait(20000))
local disk = t.git.git(dir, "diff", "--", "a.txt").stdout
row = row .. " saved"
t.ok(disk:find("+" .. row .. "\n", 1, true), disk)
t.eq(t.lua "return ned.buffer.get('a.txt').modified", false)

-- A separate change to the source prevents aborting and refuses further edits.
edit(row, " accepted")
t.lua [[ ned.buffer.get("a.txt"):insert(0, "independent\n") ]]
t.lua [[ ned.keymap.set("global", "<f9>", "list.edit_toggle") ]]
for _, keys in ipairs { "M-x list.edit_abort RET", "<f9>" } do
  t.keys(keys)
  t.settle()
  t.expect_echo_match("The file changed meanwhile")
  t.eq(t.lua "return ned.buffer.current().read_only", false)
end
point("line 30 changed")
t.type "!"
t.settle()
t.ok(not t.buffer("a.txt"):find("line 30 changed!", 1, true))

-- Only the refused field needs confirmation, both before and after a save attempt.
for _, keys in ipairs { "C-x k RET", "C-x C-s C-x k RET" } do
  t.keys(keys)
  t.settle()
  t.ok(t.screen():find("Discard 1 unwritten edit in diff: demo?", 1, true), t.screen())
  t.keys "n"
  t.settle()
  t.ok(t.buffer(diff):find("line 30 changed!", 1, true), t.buffer(diff))
end

-- Return the refused field to its accepted value. The remaining edits are in the source.
point("line 30 changed!")
t.keys "DEL"
t.settle()
t.keys "C-x k RET"
t.settle()
t.eq(t.buffer(diff), nil)
t.ok(t.buffer("a.txt"):find("independent\n", 1, true))
t.ok(t.buffer("a.txt"):find(row .. " accepted\n", 1, true))

-- The very first field now conflicts. Neither a queued edit nor its refusal may
-- let Git act on the original hunk while different text is on screen.
t.keys "M-x git.diff_unstaged RET"
t.ok(t.git.wait(20000))
point(row)
t.keys "C-x C-q"
t.settle()
local index = t.git.git(dir, "show", ":a.txt").stdout
t.lua [[
  ned.command.define("test.edit_then_stage", { doc = "Test.", run = function()
    ned.buffer.current():insert(ned.view.current():selections()[1].head, "!")
    local _, why = pcall(ned.command.run, "git.stage")
    stage_result = tostring(why)
  end })
]]
t.keys "M-x test.edit_then_stage RET"
t.settle()
t.ok(t.lua [[ return stage_result and stage_result:find("The edits are not saved", 1, true) ]], t.screen())
t.eq(t.git.git(dir, "show", ":a.txt").stdout, index)
t.expect_messages "differs from the diff at line 3"
t.keys "M-x git.discard RET"
t.settle()
t.expect_echo_match "The edits are not saved"

-- Undoing the refusal restores the displayed hunk, so Discard can ask again.
t.lua [[ ned.buffer.current():undo() ]]
t.settle()
t.keys "M-x git.discard RET"
t.settle()
t.ok(t.screen():find("Discard hunk?", 1, true), t.screen())
t.keys "n"
