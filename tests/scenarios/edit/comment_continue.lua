-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Continue comments in insert state, with one undo step for all cursors.
-- A mode can opt into line comments. A single newline can skip the prefix.

local t = ned.test
t.scheme "ned-adv360"

local function visit(name)
  t.file(name, "")
  t.open(name)
  t.settle()
  t.lua [[ ned.modal.enter("insert") ]]
end

local function fresh(text)
  local heads = {}
  local plain = text:gsub("()|", function(at)
    heads[#heads + 1] = at - 1 - #heads
    return ""
  end)
  t.lua(string.format(
    [[ local b = ned.buffer.current(); b:delete(0, b:len()); b:insert(0, %q)
       ned.view.current():set_selections({ %s }) ]], plain, table.concat(heads, ", ")))
  t.settle()
end

local function expect(name, text, why)
  t.settle()
  t.expect_text(name, (text:gsub("|", "")), why)
  local heads = {}
  for at in text:gmatch("()|") do
    heads[#heads + 1] = at - 1 - #heads
  end
  t.eq(t.lua [[
    local heads = {}
    for i, s in ipairs(ned.view.current():selections()) do heads[i] = s.head end
    return table.concat(heads, ", ")
  ]], table.concat(heads, ", "), why)
end

local function line(n)
  t.settle()
  return t.lua(string.format([[ return (ned.buffer.current():line(%d):gsub("^%%s+", "")) ]], n))
end

visit "main.c"

fresh "|\nint main() {\n}\n"
t.type "/*"
t.keys "RET"
expect("main.c", "/*\n * |\nint main() {\n}\n", "the opener")
t.type "Program's entry point"
t.keys "RET"
expect("main.c", "/*\n * Program's entry point\n * |\nint main() {\n}\n", "a continuation line")
t.keys "RET"
expect("main.c", "/*\n * Program's entry point\n |\nint main() {\n}\n", "the empty prefix ends it")
t.type "*/"
t.keys "RET"
expect("main.c", "/*\n * Program's entry point\n */\n|\nint main() {\n}\n", "after the closer")

fresh "int 界; /* a|\n */\n"
t.keys "RET"
expect("main.c", "int 界; /* a\n         * |\n */\n", "the wide character occupies two columns")
fresh "int e\u{301}; /* a|\n */\n"
t.keys "RET"
expect("main.c", "int e\u{301}; /* a\n        * |\n */\n", "a combining mark adds no column")

fresh "/*\n * a\n |*/\n"
t.keys "RET"
t.eq(line(3), "", "no prefix before the closer")
t.eq(line(4), "*/", "the closer on the next line: two lines, not three")

fresh "/** | */\nint x;\n"
t.keys "RET"
expect("main.c", "/**\n * |\n */\nint x;\n", "the split")
t.keys "C-_"
t.expect_text("main.c", "/**  */\nint x;\n", "one undo step")

fresh "/** first| | */\n"
t.keys "RET"
expect("main.c", "/** first\n *|\n * |\n */\n", "two cursors move the same closer only once")

fresh "    |/** a| */\n"
t.keys "RET"
expect("main.c", "\n|/** a\n * |\n */\n", "the star and closer follow the moved opener")

fresh "/*\n * a|\n */\n    /*\n     * b|\n     */\n"
t.keys "RET"
expect("main.c", "/*\n * a\n * |\n */\n    /*\n     * b\n     * |\n     */\n", "every cursor")
t.keys "C-_"
t.expect_text("main.c", "/*\n * a\n */\n    /*\n     * b\n     */\n", "one undo step at every cursor")

fresh "// a|\n"
t.keys "RET"
expect("main.c", "// a\n|\n", "a line comment under block")

visit "lib.rs"
t.lua [[ ned.mode.opt(ned.mode.current(ned.buffer.current())).editing.comment_continue = "all" ]]
fresh "/// a|\nfn f() {}\n"
t.keys "RET"
expect("lib.rs", "/// a\n/// |\nfn f() {}\n", "Rust's ///")
t.keys "RET"
expect("lib.rs", "/// a\n|\nfn f() {}\n", "the empty marker ends it")
fresh "// | |\nfn f() {   |\n    work();\n}\n"
t.keys "RET"
expect("lib.rs", "|\nfn f() {\n    |\n    work();\n}\n", "merging cursors at an empty marker still indents later breaks")
t.keys "C-_"
t.expect_text("lib.rs", "//  \nfn f() {   \n    work();\n}\n", "one undo restores the marker and the spaces")
t.open "main.c"
t.lua [[ ned.modal.enter("insert") ]]
fresh "// a|\n"
t.keys "RET"
expect("main.c", "// a\n|\n", "the option set for Rust's mode only")

t.lua [[ ned.opt.editing.comment_continue = "all" ]]
visit "split.py"
fresh "  |  # a|\n"
t.keys "RET"
expect("split.py", "\n|# a\n# |\n", "continued comments follow the new indentation")
t.keys "C-_"
expect("split.py", "  |  # a|\n", "one undo restores both breaks and the indentation")
fresh "  |  # a| b|\n"
t.keys "RET"
expect("split.py", "\n|# a\n# |b\n# |\n", "each continued line follows the same source")

visit "init.lua"
fresh "-- a|\n"
t.keys "RET"
expect("init.lua", "-- a\n-- |\n", "Lua's --")
fresh "--[[\n  foo|\n]]\n"
t.keys "RET"
expect("init.lua", "--[[\n  foo\n  |\n]]\n", "a long comment keeps its indentation")
fresh "s = \"-- no|\"\n"
t.keys "RET"
t.eq(line(2), "\"", "a Lua string")
visit "run.sh"
fresh "  # a|\n"
t.keys "RET"
expect("run.sh", "  # a\n  # |\n", "shell's #")

fresh "# a|\n"
t.keys "M-x"
t.type "edit.newline_no_comment"
t.keys "RET"
expect("run.sh", "# a\n|\n", "no prefix")

t.lua [[ ned.opt.editing.comment_continue = "off" ]]
visit "off.c"
fresh "/*|\n"
t.keys "RET"
t.eq(line(2), "", "off")
