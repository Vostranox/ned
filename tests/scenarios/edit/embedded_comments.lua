-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Markdown and C both ship with the editor.
local t = ned.test
t.area_keys()
t.config [[
  ned.keymap.set("global", "<f9>", "edit.comment_line")
  ned.keymap.set("global", "<f10>", "edit.comment_dwim")
  ned.keymap.set("global", "<f11>", "edit.toggle_line_comment")
]]

local source = "```c\nint a;\nint b;\n```\n"
local commented = "```c\n// int a;\n// int b;\n```\n"
t.open(t.file("code.md", source))
t.settle()
t.lua [[
  local v = ned.view.current()
  v:set_selections({{mark=v.buffer:pos{line=2}, head=v.buffer:pos{line=4}}}, {region="active"})
]]
t.keys "<f10>"
t.expect_text("code.md", commented)
t.settle()
t.lua [[
  local v = ned.view.current()
  v:set_selections({v.buffer:pos{line=2}, v.buffer:pos{line=3}})
]]
t.keys "<f10>"
t.expect_text("code.md", commented)
t.keys "<f9>"
t.expect_text("code.md", source)

-- Including the closing fence keeps the host's delimiters for both lines.
t.settle()
t.lua [[
  local v = ned.view.current()
  v:set_selections({{mark=v.buffer:pos{line=3}, head=v.buffer:len()}}, {region="active"})
]]
t.keys "<f11>"
t.expect_text("code.md", "```c\nint a;\n<!-- int b; -->\n<!-- ``` -->\n")

-- Keep the old Python tree while the fence switches to C. Its '#' is now source.
t.open(t.file("label.md", "```python\n#include <stdio.h>\n```\n"))
t.settle()
t.lua [[
  ned.syntax.hold {full=true}
  local v = ned.view.current()
  v.buffer:replace(3, 9, "c")
  v:set_selections({v.buffer:pos{line=2}})
]]
t.keys "<f11>"
t.expect_text("label.md", "```c\n<!-- #include <stdio.h> -->\n```\n")
t.lua "ned.syntax.hold {}"
t.settle()
t.keys "<f11>"
t.expect_text("label.md", "```c\n#include <stdio.h>\n```\n")
t.settle()
t.keys "<f11>"
t.expect_text("label.md", "```c\n// #include <stdio.h>\n```\n")

-- Neither cursor owns the whole block comment. Both edits must stay reversible.
local block = "```c\n/* a\nb\n*/\n```\n"
t.open(t.file("block.md", block))
t.settle()
t.lua [[
  local v = ned.view.current()
  v:set_selections({v.buffer:pos{line=2}, v.buffer:pos{line=3}})
]]
t.keys "<f11>"
t.expect_text("block.md", "```c\n<!-- /* a -->\n<!-- b -->\n*/\n```\n")
t.settle()
t.keys "<f11>"
t.expect_text("block.md", block)

t.open(t.file("metadata.md", "---\ntitle: Hello\n---\n"))
t.settle()
t.keys "<f11>"
t.expect_text("metadata.md", "<!-- --- -->\ntitle: Hello\n---\n")
t.settle()
t.keys "<f11>"
t.expect_text("metadata.md", "---\ntitle: Hello\n---\n")

-- Many cursors in one injection, well beyond the first parse checkpoint.
local many = "```c\n" .. ("// note\n"):rep(1000) .. "```\n"
t.open(t.file("many.md", many))
t.settle()
t.lua [[
  local v, heads = ned.view.current(), {}
  for line = 2, 1001 do heads[#heads + 1] = v.buffer:pos{line=line} end
  v:set_selections(heads)
]]
t.keys "<f10>"
t.expect_text("many.md", many)
t.eq(t.lua "return ned.view.current():selections()[1000].head", 5 + 999 * 8 + 3)

-- Removing the prefix collapses the first region. A backward count must
-- still apply only to the selected line.
t.open(t.file("shared.rs", "a\nb\n// c\n"))
t.lua [[ned.view.current():set_selections({{head=4,mark=6},{head=7,mark=8}},{region="active"})]]
t.keys "M-- <f9>"
t.expect_text("shared.rs", "a\nb\nc\n")

-- The second selection shares the last line of a mixed region. Toggling
-- it separately would leave only disabled() for the first toggle.
local mixed = "// disabled()\nrun()\n"
for i, key in ipairs { "<f9>", "<f10>", "<f11>" } do
  local name = "overlap" .. i .. ".rs"
  t.open(t.file(name, mixed))
  t.lua [[ned.view.current():set_selections({{mark=0,head=15},{mark=15,head=19}},{region="active"})]]
  t.keys(key)
  t.expect_text(name, "// // disabled()\n// run()\n")
  if key == "<f11>" then
    t.keys(key)
    t.expect_text(name, mixed)
  end
end

-- A bare cursor on a selected line must not add a trailing comment there.
t.open(t.file("mixed.rs", mixed))
t.lua [[ned.view.current():set_selections({{mark=0,head=15},17},{region="active"})]]
t.keys "<f10>"
t.expect_text("mixed.rs", "// // disabled()\n// run()\n")

t.open(t.file("adjacent.rs", "// a\nb\n"))
t.lua [[ned.view.current():set_selections({0,5})]]
t.keys "<f11>"
t.expect_text("adjacent.rs", "a\n// b\n")

-- A backward count at a bare cursor on a selected line reaches above it.
t.open(t.file("backward.rs", "a\nb\nccc\nd\n"))
t.lua [[ned.view.current():set_selections({{mark=4,head=5},6},{region="active"})]]
t.keys "M-- <f9>"
t.expect_text("backward.rs", "a\n// b\n// ccc\nd\n")

-- A failed toggle rolls back the shared group, leaving the next line editable.
t.open(t.file("protected.rs", " // disabled()\n run()\nnext\n"))
t.lua [[
  ned.buffer.current():set_span(0, 2, {read_only=true})
  ned.view.current():set_selections({{mark=0,head=17},{mark=17,head=21},23},{region="active"})
]]
t.keys "<f11>"
t.expect_text("protected.rs", " // disabled()\n run()\n// next\n")
