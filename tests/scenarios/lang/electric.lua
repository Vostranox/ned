-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Electric indentation waits for the current parse before displaying the edit.

local t = ned.test
t.area_keys()
t.config [[
  ned.keymap.set("global", "<f9>", "edit.open_line_below")
  ned.keymap.set("global", "<f10>", "edit.open_line_above")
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
