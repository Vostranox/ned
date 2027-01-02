-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Follow gcc errors across two files, then interrupt a build and start another.
-- An empty rebuild must keep the search in the compilation buffer.

local t = ned.test
t.scheme "ned-adv360"
t.proc.posix_shell()
-- This hidden list competes for error navigation.
t.config [[
  ned.list.define("hits", {})
  ned.locus.show {
    title = "hits",
    mode = "hits",
    display = "here",
    items = { { file = "other.c", line = 2, text = "two", severity = "warning" } },
  }
]]

local function wait_for(ready, what)
  for _ = 1, 1000 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what)
end

local function footer()
  return (t.buffer("compile") or ""):match("\n\nCompilation [^\n]* at [^\n]*\n$") ~= nil
end

local function at(name)
  return t.lua(([[
    for _, v in ipairs(ned.view.list()) do
      if v.buffer.name == %q then
        local lc = v.buffer:line_col(v:selections()[1].head)
        return ("%%d:%%d"):format(lc.line, lc.col + 1)
      end
    end
  ]]):format(name))
end

local function selected()
  return t.lua [[ return ned.view.current().buffer.name ]]
end

local function role(name)
  return t.lua(([[
    for _, v in ipairs(ned.view.list()) do
      if v.buffer.name == %q then
        return tostring(v.role)
      end
    end
  ]]):format(name))
end

local function press(keys)
  t.keys(keys)
  t.settle()
end

local function goto_line(n)
  t.lua(([[
    local v = ned.view.current()
    v:set_selections({ v.buffer:pos { line = %d } })
  ]]):format(n))
end

t.file("main.c", table.concat({
  "#include <stdio.h>",
  '#include "util.h"',
  "",
  "int main(int argc, char **argv) {",
  "    int unused = 3;",
  '    printf("%d\\n", helper(argc));',
  "    return undefined_var;",
  "}",
}, "\n") .. "\n")
t.file("util.h", "int helper(int x);\n")
t.file("util.c", '#include "util.h"\n\nint helper(int x) {\n    int y;\n    if (x = 2)\n        return y;\n}\n')
t.file("gcc.out", [[
main.c: In function ‘main’:
main.c:7:12: error: ‘undefined_var’ undeclared (first use in this function)
    7 |     return undefined_var;
      |            ^~~~~~~~~~~~~
main.c:7:12: note: each undeclared identifier is reported only once for each function it appears in
main.c:5:9: warning: unused variable ‘unused’ [-Wunused-variable]
    5 |     int unused = 3;
      |         ^~~~~~
main.c:4:27: warning: unused parameter ‘argv’ [-Wunused-parameter]
    4 | int main(int argc, char **argv) {
      |                    ~~~~~~~^~~~
util.c: In function ‘helper’:
util.c:5:9: warning: suggest parentheses around assignment used as truth value [-Wparentheses]
    5 |     if (x = 2)
      |         ^
util.c:6:16: warning: ‘y’ is used uninitialized [-Wuninitialized]
    6 |         return y;
      |                ^
util.c:4:9: note: ‘y’ was declared here
    4 |     int y;
      |         ^
]])
t.file("gcc", "cat gcc.out\nexit 1\n")
-- Messages can span 17 lines. Extra output makes the last error available while the build runs.
local slow = t.file("slow-gcc", table.concat({
  "sed -n '12,$p' gcc.out",
  "i=0",
  "while [ $i -lt 20 ]; do echo \"compiling part $i\"; i=$((i + 1)); done",
  "exec sleep 30",
}, "\n") .. "\n")
local root = slow:match("^(.*)/slow%-gcc$")

t.open "main.c"
press "SPC n f"
t.type "sh gcc main.c util.c -Wall -Wextra"
press "RET"
wait_for(footer, "the compilation's end")
t.eq(selected(), "compile", "the compilation popup is selected")

local original = t.buffer("compile")
press "C-/ g"
press "C-a"
t.type "   "
press "RET"
t.expect_echo "No compile command given"
t.eq(t.buffer("compile"), original, "a blank recompile keeps the previous output")

press ","
t.eq(at("main.c"), "7:12", "the error")
t.eq(selected(), "compile", "the focus stays")
t.eq(at("compile"), "4:1", "the list's point and arrow on the message (the header and its empty line first)")

press ","
t.eq(at("main.c"), "5:9", "the note at the error's place is skipped")
press ", , ,"
t.eq(at("util.c"), "6:16", "the second file's messages follow")
press ","
t.expect_echo "Past last error"
t.eq(at("util.c"), "6:16", "nothing moved")
press ". . . ."
t.eq(at("main.c"), "7:12", "`.` goes back message by message")

goto_line(8)
press "RET"
t.eq(selected(), "main.c")
t.eq(at("main.c"), "5:9")

press "M-g n"
t.eq(at("main.c"), "4:27")
t.eq(selected(), "main.c", "the target replaces the source in its window")
press "n"
t.eq(selected(), "util.c", "the other file, in the same window")
t.eq(at("util.c"), "5:9")
press "n n"
t.eq(at("util.c"), "6:16")
t.expect_echo "Past last error"
press "p"
t.eq(at("util.c"), "5:9", "`p` still goes back after the end (repeat-mode keeps the map)")
press "C-/ M-g n"
t.eq(at("main.c"), "7:12", "with a prefix, from the first message")

local function selected_role()
  return t.lua [[ return tostring(ned.view.current().role) ]]
end
press "C-b"
t.eq(selected(), "compile")
press "C-/ q"
t.eq(role("compile"), nil, "the list is hidden")
press "M-g n"
t.eq(role("compile"), "popup", "the list is back in the popup")
t.eq(selected_role(), "window", "the source's window has the focus")
t.eq(selected(), "main.c")
t.eq(at("main.c"), "5:9")

t.lua(([[ ned.compile.run { command = "sh slow-gcc", cwd = %q } ]]):format(root))
wait_for(function()
  return (t.buffer("compile") or ""):find("compiling part 19", 1, true) ~= nil
end, "the build's output")
t.eq(selected(), "compile")
press ","
t.eq(at("util.c"), "5:9", "a new compilation starts from its first message")
press ", ,"
t.eq(at("util.c"), "6:16")
t.expect_echo "No more errors yet"
press "C-c C-k"
wait_for(footer, "the interrupted compilation's end")
press ","
t.expect_echo "Past last error"
t.ok(t.proc.wait_idle(5000), "the job ended")

t.file("late-gcc", "while [ ! -e go ]; do sleep 0.02; done\ncat gcc.out\nexit 1\n")
t.lua(([[ ned.compile.run { command = "sh late-gcc", cwd = %q } ]]):format(root))
t.settle()
t.eq(selected(), "compile")
press ","
t.expect_echo "No more errors yet"
press "C-x o"
t.eq(selected_role(), "window")
press "M-g n"
t.expect_echo "No more errors yet"
t.eq(role("hits"), nil, "the other locus list is not walked")
t.file("go", "")
wait_for(footer, "the rebuild's end")
press "M-g n"
t.eq(at("main.c"), "7:12", "the rebuild's messages, from its first")
t.ok(t.proc.wait_idle(5000), "the jobs ended")
