-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: git

local t = ned.test
t.scheme "emacs"
local dir = t.git.fixture("demo")
t.open(dir .. "/a.txt")
t.git.wait(20000)
t.lua [[ned.popup.match { mode = "help-page", action = "side", side = "top", select = false }]]
t.keys "M-x git.status_dwim RET"
t.git.wait(20000)
t.keys "C-h k s"
t.settle()
local page = t.buffer "Help" or ""
t.ok(page:find("git.stage (found in git-page, base class)", 1, true), page)
local line = page:match "\n  (ned%.keys%.set[^\n]+)\n"
t.eq(line, 'ned.keys.set("git-status", "s", "git.stage")')
t.lua("probe = " .. line:gsub("git%.stage", "move.left"))
t.eq(t.lua [[return ned.keymap.lookup("s").cmd]], "move.left")
t.keys "q"
t.git.wait(20000)
t.keys "M-x"
t.type "git.diff_unstaged"
t.keys "RET"
t.git.wait(20000)
t.eq(t.lua [[return ned.keymap.lookup("s").cmd]], "git.stage")
t.lua "probe:remove()"
local original = t.buffer("a.txt")
local index = t.git.git(dir, "diff", "--cached").stdout

local function edit()
  local _, at = t.buffer("diff: demo"):find("\n+line 3 changed", 1, true)
  t.lua(("ned.view.current():set_selections({%d})"):format(at))
  t.keys "C-x C-q"
  t.settle()
  t.eq(t.lua "return ned.buffer.current().read_only", false)
end

edit()
t.eq(t.lua "return ned.modal.current()", "modeless")
t.keys "s u n p"
t.settle()
t.ok(t.buffer("a.txt"):find("line 3 changedsunp\n", 1, true))
t.eq(t.git.git(dir, "diff", "--cached").stdout, index)
t.keys "C-c C-k"
t.git.wait(20000)
t.eq(t.buffer("a.txt"), original)

t.scheme "ned-adv360"
edit()
t.eq(t.lua "return ned.modal.current()", "normal")
local commands = { n = "section.forward", p = "section.backward", s = "git.stage", u = "git.unstage" }
for key, command in pairs(commands) do
  t.eq(t.lua(("return ned.keymap.lookup(%q).cmd"):format(key)), command, key)
end
t.keys "t s u n p"
t.settle()
t.ok(t.buffer("a.txt"):find("line 3 changedsunp\n", 1, true))
t.keys "ESC C-c C-k"
t.git.wait(20000)
