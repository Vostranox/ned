-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Expanding the last matching directory must reuse the slash before its children.
local t = ned.test
t.config [[ ned.keymap.set("global", "C-f", "complete.at_point") ]]
t.file(".project", "")
t.file("src/subdir/test", "")

-- The second cursor needs a missing letter. The fourth belongs to another name.
local original = "src/su/test\nsrc/sudir/test\nsrc/su\nsrc/subdirector"
t.open(t.file("paths.txt", original))
t.lua [[ ned.view.current():set_selections({6, 18, 33, 40}, {primary=1}) ]]
t.keys "C-f"
t.settle()
t.keys "M-TAB"
t.settle()
t.expect_text("paths.txt", "src/subdir/test\nsrc/subdir/test\nsrc/subdir/\nsrc/subdirector")
local cursors = t.lua "return ned.view.current():selections()"
t.eq(#cursors, 4)
for i, head in ipairs { 11, 27, 43, 50 } do
  t.eq(cursors[i].head, head)
end
t.keys "C-/"
t.settle()
t.expect_text("paths.txt", original)

-- A file cannot be the parent of a later path component.
t.file("lib/model.txt", "")
t.open(t.file("files.txt", "lib/mo/test\nlib/mo"))
t.lua [[ ned.view.current():set_selections({6, 18}, {primary=2}) ]]
t.keys "C-f"
t.settle()
t.keys "M-TAB"
t.settle()
t.expect_text("files.txt", "lib/mo/test\nlib/model.txt")
t.keys "C-g"

-- In a command, narrow two choices to one and expand before an existing separator.
t.file("src/subtree/test", "")
t.lua [[ ned.opt.prompt.completion_ui = "popup" ]]
t.keys "M-x compile.project RET"
t.settle()
t.type "cat src/su/test"
t.lua [[
  local b = ned.buffer.current()
  ned.view.current():set_selections({ b:len() - #"/test" })
]]
local function input()
  return t.lua [[ return ned.buffer.current():text():match("^Compile %b(): (.*)$") ]]
end
t.keys "TAB"
t.settle()
t.eq(input(), "cat src/sub/test")
t.keys "d"
t.settle()
t.keys "M-TAB"
t.settle()
t.eq(input(), "cat src/subdir/test")
t.eq(t.lua [[return ned.buffer.current():len() - ned.view.current():selections()[1].head]], #"test")
