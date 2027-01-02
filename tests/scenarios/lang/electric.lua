-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Electric indentation waits for the current parse before displaying the edit.

local t = ned.test
t.area_keys()
t.config [[
  ned.keymap.set("global", "<f6>", "undo.buffer")
  ned.keymap.set("global", "<f7>", "edit.indent_selection")
  ned.keymap.set("global", "<f8>", "edit.outdent_lines")
  ned.keymap.set("global", "<f9>", "edit.open_line_below")
  ned.keymap.set("global", "<f10>", "edit.open_line_above")
  ned.keymap.set("global", "<f11>", "edit.indent_for_tab")
  ned.keymap.set("global", "<f12>", "edit.indent_region")
]]

local function at(pos)
  t.lua(("ned.view.current():set_selections({ %d })"):format(pos))
end

local function head()
  return t.lua "return ned.view.current():selections()[1].head"
end

t.file("main.c", "int main(void)\n{\n    foo();\n}\n")
t.open "main.c"
t.settle()
t.eq(t.lua "return ned.mode.current()", "c", "the C mode")
t.eq(t.lua "return ned.language.of()", "c")

at(27)
local before = t.publishes()
t.keys "RET"
t.expect_text("main.c", "int main(void)\n{\n    foo();\n    \n}\n")
t.eq(head(), 32, "point after the new indentation")
t.ok(t.publishes() - before <= 2, "one frame for the command, one for the reparse")
t.settle()

t.lua "local b = ned.buffer.current(); b:delete(0, b:len()); b:insert(0, 'int f(void)\\n{   \\n}\\n')"
at(16)
t.keys "RET"
t.settle()
t.expect_text("main.c", "int f(void)\n{\n    \n}\n")

t.lua "local b = ned.buffer.current(); b:delete(0, b:len()); b:insert(0, 'int f(void)\\n{\\nx = 1;\\n}\\n')"
at(14)
t.keys "TAB"
t.settle()
t.expect_text("main.c", "int f(void)\n{\n    x = 1;\n}\n")
t.eq(head(), 18, "point after the indentation")

at(18)
t.keys "<f9>"
t.settle()
t.expect_text("main.c", "int f(void)\n{\n    x = 1;\n    \n}\n")
t.eq(head(), 29)
at(18)
t.keys "<f10>"
t.settle()
t.expect_text("main.c", "int f(void)\n{\n    \n    x = 1;\n    \n}\n")

t.lua "local b = ned.buffer.current(); b:delete(0, b:len()); b:insert(0, 'int f(void)\\n{\\nif (x)\\n{\\ny();\\n}\\n}\\n')"
t.lua "local b = ned.buffer.current(); ned.view.current():set_selections({ { head = 0, mark = b:len() } }, { region = 'active' })"
t.keys "<f12>"
t.settle()
t.expect_text("main.c", "int f(void)\n{\n    if (x)\n    {\n        y();\n    }\n}\n")

t.lua "local b = ned.buffer.current(); b:delete(0, b:len()); b:insert(0, 'int f(void)\\n{\\n    if (x) {\\n        y();\\n        \\n}\\n')"
at(48)
t.type "}"
t.settle()
t.expect_text("main.c", "int f(void)\n{\n    if (x) {\n        y();\n    }\n}\n")
t.eq(head(), 45, "point after the brace")

t.lua "local b = ned.buffer.current(); b:delete(0, b:len()); b:insert(0, 'a\\n  \\nb\\nc\\n')"
t.lua "ned.view.current():set_selections({ { head = 0, mark = 7 } }, { region = 'active' })"
t.keys "C-u 2 C-x TAB"
t.expect_text("main.c", "  a\n\n  b\nc\n")
t.keys "C-x TAB"
t.expect_echo(nil)
t.keys "<right> <right>"
t.expect_text("main.c", "    a\n\n    b\nc\n")
t.keys "S-<left>"
t.expect_text("main.c", "a\n\nb\nc\n")

local stats = t.lua "local s = ned.syntax.stats(); return { s.calls, s.fresh + s.waited }"
t.ok(stats[1] >= 5, "the barrier ran for each command")
t.eq(stats[1], stats[2], "every wait ended with a fresh tree")

t.file("app.py", "def f():\n")
t.open "app.py"
t.settle()
at(8)
t.keys "RET"
t.settle()
t.expect_text("app.py", "def f():\n    \n")

t.open(t.file("pair-split.py", "    f()\n"))
t.settle()
t.lua [[
  ned.opt.editing.auto_pairs = true
  ned.view.current():set_selections({2,6})
]]
t.keys "RET"
t.settle()
t.expect_text("pair-split.py", "\nf(\n    \n)\n", "the pair uses the opener's final indentation")
t.eq(head(), 1)
t.eq(t.lua "return ned.view.current():selections()[2].head", 8)
t.keys "<f6>"
t.expect_text("pair-split.py", "    f()\n", "one undo restores both cursors' changes")
t.lua "ned.opt.editing.auto_pairs = false"

t.open(t.file("cycle.py", "def f():\nwork()\n"))
t.settle()
t.lua "ned.view.current():set_selections({ 9, 13 })"
t.keys "<f11>"
t.settle()
t.expect_text("cycle.py", "def f():\n    work()\n")
t.eq(head(), 13, "the first cursor follows the indentation")
t.keys "<f11>"
t.settle()
t.expect_text("cycle.py", "def f():\nwork()\n", "two cursors cycle the same line only once")
t.eq(t.lua "return ned.view.current():selections()[2].head", 13, "the second cursor stays after work")

t.open(t.file("shift.py", "    value\n"))
t.settle()
t.lua [[
  ned.view.current():set_selections({ { head = 0, mark = 1 }, { head = 4, mark = 9 } }, { region = "active" })
]]
t.keys "<f7>"
t.expect_text("shift.py", "        value\n", "a selection within the replaced indentation cannot insert a second tab")
t.keys "<f6>"
t.expect_text("shift.py", "    value\n", "one undo restores the shared line")
t.eq(t.lua "return ned.view.current():selections()[1].mark", 1, "undo restores the selection inside the spaces")
t.keys "<f7>"
t.lua "ned.view.current():set_selections({ 2, 10 })"
t.keys "<f8>"
t.expect_text("shift.py", "    value\n", "two cursors remove only one level")
t.eq(head(), 4, "the cursor inside the indentation follows it")
t.eq(t.lua "return ned.view.current():selections()[2].head", 6, "the cursor inside value stays there")

-- A cursor moving out of indentation must carry its empty active mark,
-- even on a shared line or when Tab leaves the existing spacing alone.
for i, case in ipairs {
  { "<f7>", "        foo\n bar\n", 1, 13, 16, "        x       foo\n    x\n" },
  { "<f8>", "        foo\n bar\n", 1, 13, 16, "    xfoo\nx\n" },
  { "<f8>", "        foo\n", 1, 9, 11, "    xfx\n" },
  { "<f7>", "    work()\n", 2, 6, 7, "        x        woxk()\n" },
  { "<f11>", "def f():\nwork()\n", 9, 11, 12, "def f():\n    xwoxrk()\n" },
  { "<f11>", "if ok:\n    foo\n    bar\n", 8, 19, 22, "if ok:\n    xfoo\n    x\n" },
} do
  local name = "empty-mark-" .. i .. ".py"
  t.open(t.file(name, case[2]))
  t.settle()
  t.lua(([[
    ned.view.current():set_selections({{head=%d,mark=%d},{head=%d,mark=%d}}, {region="active"})
  ]]):format(case[3], case[3], case[4], case[5]))
  t.keys(case[1])
  t.settle()
  t.eq(t.lua "return ned.view.current():selections()[1].mark", head(), "the first region stays empty")
  t.keys "x"
  t.expect_text(name, case[6])
end

-- Bare cursors use the new columns of earlier lines, just like selected blocks.
for _, case in ipairs {
  { "nested.rs", "fn f() {\nif x {\nfoo();\nbar();\n}\n}\n",
    "fn f() {\n    if x {\n        foo();\n        bar();\n    }\n}\n" },
  { "nested.c", "int f() {\nif (x) {\nfoo();\nbar();\n}\n}\n",
    "int f() {\n    if (x) {\n        foo();\n        bar();\n    }\n}\n" },
  { "nested.lua", "function f()\nif x then\nfoo()\nbar()\nend\nend\n",
    "function f()\n    if x then\n        foo()\n        bar()\n    end\nend\n" },
  { "nested.el", "(defun test ()\n(when t\n(foo)\n(bar)))\n",
    "(defun test ()\n  (when t\n    (foo)\n    (bar)))\n" },
} do
  t.open(t.file(case[1], case[2]))
  t.settle()
  local points = {}
  for pos in case[2]:gmatch("\n()[^\n]") do points[#points+1] = pos - 1 end
  t.lua("ned.view.current():set_selections({" .. table.concat(points, ",") .. "})")
  t.keys "<f11>"
  t.settle()
  t.expect_text(case[1], case[3], "indent nested lines from top to bottom")
  t.keys "<f6>"
  t.expect_text(case[1], case[2], "one undo restores all lines")
end

local branches = "if ready:\na()\nb()\nelse:\nc()\nkeep()\nd()\n"
t.open(t.file("branches.py", branches))
t.settle()
for _, case in ipairs { {"<f11>", "active"}, {"<f12>", "active"}, {"<f12>", "inactive"} } do
  t.lua(([[
    ned.view.current():set_selections({
      { head = 10, mark = 13 }, { head = 14, mark = 17 }, { head = 18, mark = 23 },
      { head = 24, mark = 27 }, { head = 35, mark = 38 },
    }, { region = %q })
  ]]):format(case[2]))
  t.keys(case[1])
  t.settle()
  t.expect_text("branches.py", "if ready:\n    a()\n    b()\nelse:\n    c()\nkeep()\nd()\n",
                "adjacent selections share indentation, keeping the dedent and the gap")
  t.keys "<f6>"
  t.expect_text("branches.py", branches, "one undo for both selected runs")
end
t.lua [[ ned.view.current():set_selections({ { head = 10, mark = 17 } }, { region = "inactive" }) ]]
t.keys "<f11>"
t.settle()
t.expect_text("branches.py", "if ready:\n    a()\nb()\nelse:\nc()\nkeep()\nd()\n",
              "Tab ignores an inactive mark and indents only the cursor line")

t.open(t.file("shared.py", "if ready:\na()\nb()\n"))
t.settle()
t.lua [[
  ned.buffer.current():set_span(13, 14, {read_only=true})
  ned.view.current():set_selections({ {head=10, mark=11}, {head=11, mark=17} }, {region="active"})
]]
t.keys "<f12>"
t.settle()
t.expect_text("shared.py", "if ready:\n    a()\nb()\n",
              "a protected line cannot prevent the other selection from indenting its own line")

local partial = "abc \nxyz\nw "
t.open(t.file("partial.py", partial))
t.settle()
t.lua [[
  ned.buffer.current():set_span(5, 7, {read_only=true})
  ned.view.current():set_selections({ 6, 11 })
]]
t.keys "RET"
t.settle()
t.expect_text("partial.py", "abc \nxyz\nw\n", "only the cursor that inserted a break trims its old line")
t.eq(head(), 6, "the cursor in protected text stays in place")
t.keys "<f6>"
t.expect_text("partial.py", partial, "one undo removes the successful break and restores its trailing space")

t.open(t.file("blocked.c", "int f(void)\n{\n    }\nint g(void)\n{\n    \n"))
t.settle()
t.lua [[
  ned.buffer.current():set_span(18, 20, {read_only=true})
  ned.view.current():set_selections({ 19, 38 })
]]
t.type "}"
t.settle()
t.expect_text("blocked.c", "int f(void)\n{\n    }\nint g(void)\n{\n}\n",
              "only a newly inserted brace triggers indentation")
t.eq(head(), 19, "the cursor after the protected brace stays in place")

local both = "int f(void)\n{\n    \nint g(void)\n{\n    \n"
t.open(t.file("protected.c", both))
t.settle()
t.lua [[
  ned.buffer.current():set_span(34, 35, {read_only=true})
  ned.view.current():set_selections({ 18, 37 })
]]
t.type "}"
t.settle()
t.expect_text("protected.c", "int f(void)\n{\n}\nint g(void)\n{\n    }\n",
              "protected indentation on a later line leaves the earlier line editable")
t.keys "<f6>"
t.expect_text("protected.c", "int f(void)\n{\n    }\nint g(void)\n{\n    }\n",
              "the first undo restores indentation and keeps both braces")
t.keys "<f6>"
t.expect_text("protected.c", both, "the next undo removes both braces")

t.open(t.file("lines.txt", "abc\r\ndef\r\n"))
t.settle()
t.lua "ned.view.current():set_selections({ 1, 2, 6, 7 })"
t.keys "<f10>"
t.settle()
t.expect_text("lines.txt", "\r\n\r\nabc\r\n\r\n\r\ndef\r\n", "each cursor opens a line above")
for i, pos in ipairs { 0, 2, 9, 11 } do
  t.eq(t.lua(("return ned.view.current():selections()[%d].head"):format(i)), pos)
end

local header = 0
local function newline(ext, before, following, expected)
  header = header + 1
  local path = ext == "cmake" and "build/CMakeLists.txt" or "block." .. ext
  -- Each case starts with a new visit, including a parse of the unfinished source.
  local name = ("header%d/"):format(header) .. path
  t.open(t.file(name, before .. following))
  t.settle()
  at(#before)
  t.keys "RET"
  t.settle()
  local prefix = t.lua("return ned.buffer.current():text()"):sub(1, head())
  t.eq(prefix:match("[^\n]*$"), expected, ext .. " after " .. before)
end

for _, group in ipairs {
  { "rs", "\n\nfn other() {\n    x();\n}\n", {
    { "fn main() {", "    " },
    { "fn main() {\n    let x = 1;", "    " },
    { "fn main() {\n    if x {", "        " },
    { "    let x = foo(", "        " },
  } },
  { "go", "\n\nfunc other() {\n\tx()\n}\n", {
    { "package a\n\nfunc main() {", "\t" },
    { "package a\n\ntype A struct {", "\t" },
    { "package a\n\nimport (", "\t" },
    { "package a\n\nfunc main() {\n\tx := 1", "\t" },
  } },
  { "lua", "\n\nfunction other()\n    x()\nend\n", {
    { "function main()", "    " }, { "if x then", "    " }, { "local t = {", "    " },
    { "function main()\n    local x = 1", "    " },
  } },
  { "cmake", "\n\nfunction(other)\n  x()\nendfunction()\n", {
    { "function(build)", "  " }, { "if(X)", "  " },
  } },
  { "sh", "\n\nother() {\n    x\n}\n", {
    { "main() {", "    " }, { "if true; then", "    " }, { "for x in a; do", "    " },
  } },
} do
  for _, following in ipairs { "", group[2] } do
    for _, pair in ipairs(group[3]) do newline(group[1], pair[1], following, pair[2]) end
  end
end
newline("zig", "pub fn main() void {", "", "    ")
newline("json", "{", "", "    ")
newline("toml", "a = [", "", "  ")
newline("rs", "fn main() {}", "", "")
newline("lua", "function main() end", "", "")
newline("c", "namespace_t x;", "", "")
newline("cpp", "namespace a {", "", "")
newline("rs", "fn a() {", "\n}\n", "    ")

t.open(t.file("tab.rs", "fn main() {\n"))
t.settle()
t.keys "M-> TAB"
t.settle()
t.expect_text("tab.rs", "fn main() {\n    ")

t.open(t.file("typed.rs", ""))
t.type "fn main() {"
t.keys "RET"
t.type "let x = 1;"
t.keys "RET"
t.type "}"
t.settle()
t.expect_text("typed.rs", "fn main() {\n    let x = 1;\n}")

local tick = string.char(96)
for _, case in ipairs {
  { "java", 'class A {\n    String s = """\n  Hi\n    Bob\n""";\n}\n' },
  { "kt", 'fun f() {\n    val s = """Hi\n  Bob\n"""\n}\n' },
  { "cs", 'class A {\n    string s = @"Hi\n  Bob\n";\n}\n' },
  { "dart", "void f() {\n  var s = '''Hi\n  Bob\n''';\n}\n" },
  { "odin", "f :: proc() {\n    s := " .. tick .. "Hi\n  Bob\n" .. tick .. "\n}\n" },
  { "cpp", 'void f() {\n    auto s = R"(Hi\n  Bob\n)";\n}\n' },
  { "toml", 'body = """Hi\n    Bob\n"""\n' },
  { "js", "const s = " .. tick .. "Hi\n  Bob\n" .. tick .. ";\n" },
  { "js", "const re = /'/;\nfunction f() {\nreturn 1;\n}\n",
    "const re = /'/;\nfunction f() {\n    return 1;\n}\n" },
  { "c", 'void f(void) {\nputs("a"\n"b");\nint x;\n}\n',
    'void f(void) {\n    puts("a"\n        "b");\n    int x;\n}\n' },
  { "sh", "f() {\nx=1\n}\n", "f() {\n    x=1\n}\n" },
} do
  local file = (case[3] and "code." or "literal.") .. case[1]
  t.open(t.file(file, case[2]))
  t.settle()
  t.keys "C-x h <f12>"
  t.settle()
  t.eq(t.buffer(file), case[3] or case[2], file)
end
t.open(t.file("closer.cpp", 'auto a = R"(\n  x\n'))
t.keys "M->"
t.type ')";'
t.settle()
t.expect_text("closer.cpp", 'auto a = R"(\n  x\n)";')
t.open(t.file("leave.js", "const a = " .. tick .. "\n  <div>\n" .. tick .. ";\n"))
t.keys "C-n C-e RET"
t.settle()
t.expect_text("leave.js", "const a = " .. tick .. "\n  <div>\n\n" .. tick .. ";\n")

local headings = "* One\ntext\n** Two\nmore\n"
t.open(t.file("headings.org", headings))
t.keys "TAB C-n C-n TAB"
t.settle()
t.expect_text("headings.org", headings)

-- A mark one byte into the next line selects its tab. Ending at the
-- beginning of that line must still exclude it, in either direction.
t.lua "ned.opt.editing.tab_width = 4"
local tabbed = "\tfoo\n\t  bar\n\tbaz\n"
for i, case in ipairs {
  { 0, 6, "bar" }, { 6, 0, "bar" },
  { 0, 5, "\t  bar" }, { 5, 0, "\t  bar" },
} do
  local name = "tab-end-" .. i .. ".txt"
  t.open(t.file(name, tabbed))
  t.lua(([[
    ned.view.current():set_selections({{head=%d,mark=%d},{head=13,mark=16}}, {region="active"})
  ]]):format(case[1], case[2]))
  t.keys "<f8> <f8>"
  t.expect_text(name, "foo\n" .. case[3] .. "\nbaz\n", "repeat outdent on the same lines")
end

-- The other cursor shifts this line first. Its replacement must not turn
-- the selected whitespace into a bare cursor that inserts a second Tab.
t.open(t.file("repeat-shift.txt", "    work()\n"))
t.lua [[
  ned.view.current():set_selections({{head=0,mark=1},{head=6,mark=7}}, {region="active"})
]]
t.keys "<f7> <f7>"
t.expect_text("repeat-shift.txt", "            work()\n", "each Tab shifts the shared line once")
t.keys "<f6>"
t.expect_text("repeat-shift.txt", "        work()\n", "undo only the second shift")
