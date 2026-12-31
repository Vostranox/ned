-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc, git

-- Keys of single pages: letters without a use in a list, a picture, a git diff while you edit it and the Live panel.

local t = ned.test
t.scheme "emacs"

local function press(keys)
  t.keys(keys)
  t.settle()
end
local function head()
  return t.lua [[ return ned.view.current():selections()[1].head ]]
end
local function runs(keys)
  return t.lua(("return ned.keymap.lookup(%q).cmd"):format(keys))
end

t.open(t.file("a.diff", "--- a\n+++ b\n@@ -1 +1 @@\n-one\n+two\n\n--- c\n+++ d\n"))
press "M-< M-}"
t.eq(head(), 34, "M-} moves by a paragraph")
press "C-x 2"
local window = t.lua [[ return ned.window.current().id ]]
press "M-o"
t.ok(t.lua [[ return ned.window.current().id ]] ~= window, "M-o goes to the other window")
press "C-x 1 C-x C-b"
t.eq(t.lua [[ return ned.buffer.current().mode ]], "buffer-list")
local at = head()
press ", . + i"
t.eq(t.lua [[ return ned.buffer.current().mode ]], "buffer-list")
t.eq(head(), at, "the letters do nothing")

local dir = t.git.fixture("demo")
t.open(dir .. "/a.txt")
t.git.wait(20000)
press "M-x"
t.type "git.diff_unstaged"
press "RET"
t.git.wait(20000)
t.eq(runs "C-c C-o", nil)
local _, line = t.buffer("diff: demo"):find("\n+line 3 changed", 1, true)
t.lua(("ned.view.current():set_selections({%d})"):format(line))
press "C-x C-q M-b M-d"
t.ok(t.buffer("a.txt"):find("line 3 \n", 1, true), t.buffer "a.txt")
t.eq(runs "C-c C-o", "diff.other_side")
press "C-c C-k"
t.git.wait(20000)

press "M-m l o"
t.eq(t.lua [[ return ned.buffer.current().mode ]], "live-panel")
for key, command in pairs { k = "live.kill", K = "live.close_finished", s = "live.send_selection", l = "live.copy_output" } do
  t.eq(runs(key), command, key)
end
