-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: clip

-- Filling preserves point within a word and keeps quoted paragraphs aligned.

local t = ned.test
t.area_keys()
t.config [[
  ned.modal.initial_state { plain = "modeless", xprog = "modeless", text = "modeless" }
  ned.mode.define_major("xprog", { parent = "code" })
]]

local function state()
  return t.ext("clip", "state")
end

local function fresh(text, at)
  t.lua [[ local b = ned.buffer.current(); b:delete(0, b:len()) ]]
  t.type(text)
  t.lua(string.format("ned.view.current():set_selections({ %d })", at))
end

fresh("a      b      c", 15)
t.keys "M-q"
t.eq(state().text, "a b c")
t.eq(state().head, 5)
t.type "X"
t.eq(state().text, "a b cX", "the cursor is inside the text")

fresh("one    two    three four", 19)
t.keys "M-q"
t.eq(state().text, "one two three four")
t.eq(state().head, 13)

fresh("one    two    three", 0)
t.lua [[
  ned.view.current():set_selections({{head=1,mark=2},{head=8,mark=9},{head=15,mark=16}},
    {region="active",primary=2})
]]
t.keys "M-q"
t.eq(state().text, "one two three")
local shared = t.lua "return ned.view.current():selections()"
t.eq(#shared, 3, "each region follows its word in the shared paragraph")
for i, head in ipairs {1, 5, 9} do
  t.eq(shared[i].head, head)
  t.eq(shared[i].mark, head + 1)
end
t.ok(shared[2].primary, "the middle cursor still leads")

-- Both regions include the middle paragraph and a paragraph of their own.
for _, case in ipairs {
  { "{head=8,mark=4},{head=22,mark=32}", 6, 2, 14, 22 },
  { "{head=4,mark=8},{head=32,mark=22}", 2, 6, 22, 14 },
} do
  fresh("a   b\n\none    two    three\n\nx   y", 0)
  t.lua(('ned.view.current():set_selections({%s}, {region="active"})'):format(case[1]))
  t.keys "M-q"
  t.eq(state().text, "a b\n\none two three\n\nx y")
  local sels = t.lua "return ned.view.current():selections()"
  t.eq(#sels, 2)
  t.eq(sels[1].head, case[2])
  t.eq(sels[1].mark, case[3])
  t.eq(sels[2].head, case[4])
  t.eq(sels[2].mark, case[5])
end

fresh("> aaa bbb\n> ccc", 0)
t.keys "M-q"
t.eq(state().text, "> aaa bbb ccc")
t.lua [[ ned.option.set("ui.fill_column", 6, { buffer = ned.buffer.current() }) ]]
fresh("> aa bb cc", 0)
t.keys "M-q"
t.eq(state().text, "> aa\n  bb\n  cc")
t.lua [[ ned.option.set("ui.fill_column", 70, { buffer = ned.buffer.current() }) ]]

fresh("a\nb\n\nc\nd", 0)
t.keys "C-x h M-q"
t.eq(state().text, "a b\n\nc d")

-- Typing the text would trigger automatic indentation.
local code = "fn main() {\n    let x = 1;\n    let y = 2;\n}\n"
fresh("", 0)
t.lua(string.format("ned.buffer.current():insert(0, %q)", code))
t.lua "ned.view.current():set_selections({ 14 })"
t.lua [[ ned.mode.set("xprog") ]]
t.keys "M-q"
t.eq(state().text, code, "code is not filled")
t.lua "ned.view.current():set_selections({ { mark = 12, head = 41 } }, { region = 'active' })"
t.keys "M-q"
t.ok(state().text:find("let x = 1; let y = 2;", 1, true), "a region of code is filled: " .. state().text)
t.lua [[ ned.mode.set("plain") ]]

t.open(t.file("note.py", "# a   note\nx = 1\ny = 2\n"))
t.settle()
t.keys "C-SPC C-e M-q"
t.expect_text("note.py", "# a note\nx = 1\ny = 2\n")

t.open(t.file("markers.rs", "// note\n/// docs\n//! inner\n"))
t.settle()
t.keys "C-x h M-q"
t.expect_text("markers.rs", "// note\n/// docs\n//! inner\n")

t.open(t.file("script.py", "#!/usr/bin/env python3\n# one\n# two\n"))
t.settle()
t.keys "C-n M-q"
t.expect_text("script.py", "#!/usr/bin/env python3\n# one two\n")

t.open(t.file("partial.py", "# intro one two\n# three four"))
t.settle()
t.lua [[
  ned.option.set("ui.fill_column", 16, { buffer = ned.buffer.current() })
  ned.view.current():set_selections({{mark=8, head=ned.buffer.current():len()}}, {region="active"})
]]
t.keys "M-q"
t.expect_text("partial.py", "# intro one two\n# three four")
t.lua [[ ned.view.current():set_selections({{mark=8, head=ned.buffer.current():len()}}, {region="active"}) ]]
t.keys "C-u M-q"
t.expect_text("partial.py", "# intro one  two\n# three four")

t.open(t.file("inline.py", "x = 1  # note work()\n"))
t.settle()
t.lua [[
  ned.option.set("ui.fill_column", 16, { buffer = ned.buffer.current() })
  ned.view.current():set_selections({{mark=9, head=20}}, {region="active"})
]]
t.keys "M-q"
t.expect_text("inline.py", "x = 1  # note\n# work()\n")

t.open(t.file("values.py", "values = [\n    -1,\n    -2,\n]\n"))
t.settle()
t.keys "C-n C-a C-SPC C-n C-e M-q"
t.expect_text("values.py", "values = [\n    -1, -2,\n]\n")

t.file("crlf.txt", "aa bb\r\ncc\r\n")
t.keys "C-x C-f"
t.type "crlf.txt"
t.keys "RET"
t.lua [[ ned.option.set("ui.fill_column", 5, { buffer = ned.buffer.current() }) ]]
t.keys "M-q"
t.expect_text("crlf.txt", "aa bb\r\ncc\r\n")
t.keys "M-< M-q"
t.lua [[ ned.option.set("ui.fill_column", 70, { buffer = ned.buffer.current() }) ]]
t.keys "M-q"
t.expect_text("crlf.txt", "aa bb cc\r\n")
t.lua [[ ned.option.set("ui.fill_column", 3, { buffer = ned.buffer.current() }) ]]
t.keys "M-q"
t.expect_text("crlf.txt", "aa\r\nbb\r\ncc\r\n")

local fence = "\n| a  | b |\n```txt\nfirst\n\nx   y\nz\n```\n"
t.open(t.file("items.md", "- Äpfel   rot\n- Birnen\n  gelb\n- Brot\n1. Ei\n2. Tee" .. fence))
t.settle()
t.keys "C-n C-n M-q"
t.expect_text("items.md", "- Äpfel   rot\n- Birnen gelb\n- Brot\n1. Ei\n2. Tee" .. fence)
t.lua [[ ned.view.current():set_selections({ ned.buffer.current():text():find("x   y", 1, true) - 1 }) ]]
t.keys "M-q"
t.keys "C-x h M-q"
t.expect_text("items.md", "- Äpfel rot\n- Birnen gelb\n- Brot\n1. Ei\n2. Tee" .. fence)
t.open(t.file("months.org", "* März\n* April\nfirst\nsecond\n"))
t.settle()
t.keys "C-x h M-q"
t.expect_text("months.org", "* März\n* April\nfirst second\n")

local drawer = "* Task\n:PROPERTIES:\n:ID: order-123\n:END:\n"
for i, keys in ipairs { "C-n C-n C-n C-n M-q", "C-n C-n C-SPC M-> M-q" } do
  local name = ("drawer%d.org"):format(i)
  t.open(t.file(name, drawer .. "Check on\nshipping.\n"))
  t.keys(keys)
  t.expect_text(name, drawer .. "Check on shipping.\n")
end

local limits = "Defaults\n- Set the limit to\n  -1 to disable\n- Pass\n  -v for details\n"
t.open(t.file("limits.md", limits))
t.settle()
t.keys "C-n M-q"
t.expect_text("limits.md", "Defaults\n- Set the limit to -1 to disable\n- Pass\n  -v for details\n")
t.keys "C-n C-n M-q"
t.expect_text("limits.md", "Defaults\n- Set the limit to -1 to disable\n- Pass -v for details\n")
t.open(t.file("flags.md", limits .. "> 1. Use\n>    -q for quiet\n"))
t.settle()
t.keys "C-x h M-q"
t.expect_text("flags.md", "Defaults\n- Set the limit to -1 to disable\n- Pass -v for details\n> 1. Use -q for quiet\n")

local nested = "- ~~~python\n  x = 1\n\n  y   = 2\n  ~~~\n\n> 1. ```sh\n>   echo   hello\n>   ```\n\n"
t.open(t.file("nested.md", nested .. "ordinary   text\n\n# A   heading\n"))
t.settle()
t.keys "C-n C-n C-n M-q"
t.expect_text("nested.md", nested .. "ordinary   text\n\n# A   heading\n")
t.lua(("ned.view.current():set_selections({%d})"):format(#nested))
t.keys "M-q"
t.expect_text("nested.md", nested .. "ordinary text\n\n# A   heading\n")
t.keys "C-x h M-q"
t.expect_text("nested.md", nested .. "ordinary text\n\n# A   heading\n")

for name, setting in pairs { ["options.yaml"] = "port: 80", ["options.toml"] = "port = 80" } do
  t.open(t.file(name, "# one   two\n# three\n" .. setting .. "\n# four\n# five\n"))
  t.settle()
  t.keys "M-q"
  t.expect_text(name, "# one two three\n" .. setting .. "\n# four\n# five\n")
  t.keys "C-x h M-q"
  t.expect_text(name, "# one two three\n" .. setting .. "\n# four five\n")
end

local row = "see `x` here\n\n"
local many = row:rep(4998)
t.open(t.file("many.md", "first   row\n\n" .. many .. "last   row\n"))
t.settle()
t.lua [[
  local heads = { 0 }
  for at in ned.buffer.current():text():gmatch("\n\n()") do heads[#heads + 1] = at - 1 end
  ned.view.current():set_selections(heads)
]]
t.eq(t.lua "return #ned.view.current():selections()", 5000)
t.keys "M-q"
t.expect_text("many.md", "first row\n\n" .. many .. "last row\n")

local fenced = "//! ~~~\n//! a\n//!\n//! b\n//! c\n//! ~~~\n"
local example = "/// " .. string.rep("`", 3) .. "\n"
local code_block = example .. "/// a\n/// b\n" .. example
for i, case in ipairs {
  { "go", "// data is\n// the greeting.\n//go:embed a.txt\n", "// data is the greeting.\n//go:embed a.txt\n" },
  { "go", "//go:build linux\n// +build linux\n" },
  { "go", "//go:embed a.txt\n//go:embed b.txt\n" },
  { "go", "// text here\n//nolint:all\n" },
  { "ts", "// Missing argument.\n// @ts-expect-error\n" },
  { "js", "// Debug output.\n// eslint-disable-next-line no-console\n" },
  { "py", "# Preserve columns.\n# fmt: off\n" },
  { "cpp", "// Aligned by hand.\n// clang-format off\n" },
  { "sh", "# Intentional split.\n# shellcheck disable=SC2086\n" },
  { "cpp", "// Use\n// clang-format offline\n", "// Use clang-format offline\n" },
  { "rs", "// Use\n// @ts-expect-error\n", "// Use @ts-expect-error\n" },
  { "rs", fenced, nil, 4 },
  { "rs", example .. "/// a\n/// b\n", nil, 2 },
  { "rs", example .. "/// a\n\n/// b\n/// c\n", example .. "/// a\n\n/// b c\n", 4 },
  { "rs", "/// one\n/// two\n" .. code_block, "/// one two\n" .. code_block },
  { "rs", "/// - first item\n/// - second item\n" },
  { "rs", "/// # Examples\n/// text here\n" },
  { "rs", "/// | a | b |\n/// | - | - |\n" },
  { "rs", "// one\n// two\n", "// one two\n" },
  { "rs", "//one\n//two\n", "//one two\n" },
  { "py", "# text\n#%%\n" },
} do
  for _, scope in ipairs { "point", "region" } do
    local name = ("fill%d%s.%s"):format(i, scope, case[1])
    t.open(t.file(name, case[2]))
    t.settle()
    if scope == "region" then
      t.keys "C-x h"
    else
      for _ = 2, case[4] or 1 do t.keys "C-n" end
    end
    t.keys "M-q"
    t.eq(t.buffer(name), case[3] or case[2], name)
  end
end
t.open(t.file("inside.rs", fenced))
t.settle()
t.keys "C-n C-n C-n C-SPC C-n C-e M-q"
t.expect_text("inside.rs", fenced, "the opening fence precedes the region")

t.open(t.file("items.rs", "/// - one two three\n/// - four\n"))
t.lua [[ ned.option.set("ui.fill_column", 13, { buffer = ned.buffer.current() }) ]]
t.keys "M-q"
t.expect_text("items.rs", "/// - one two\n///   three\n/// - four\n")
