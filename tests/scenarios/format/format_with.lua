-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- Formatter preferences and fallback apply to selections and saves even with a server running.

local t = ned.test
t.scheme "emacs"

local function have(program)
  return t.proc.run("sh", "-c", "command -v " .. program).code == 0
end

if not have "clang-format" then
  print("format/format_with: skipped, no clang-format installed")
  return
end

local function wait_for(ready, what)
  for _ = 1, 1500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\necho: %s\n%s"):format(what, tostring(t.echo()), t.buffer("Messages") or ""))
end

local function read(path)
  local f = io.open(path)
  if not f then
    return ""
  end
  local text = f:read("a")
  f:close()
  return text
end

local function run(keys)
  t.lua [[ ned.message("") ]]
  t.keys(keys)
  wait_for(function()
    local e = t.echo()
    return e and (e:match("^Formatted") or e:match("^Already formatted"))
  end, "the outcome of " .. keys)
  return (t.echo():gsub(" %([%d%.]+ s%)$", ""))
end

local log = t.file("clang-format.log", "")
local wrapper = t.file("bin/clang-format-logged", ([[#!/bin/sh
echo run >> %q
exec clang-format "$@"
]]):format(log))
t.proc.script(wrapper)
t.lua(([[ ned.opt.format.clang_format_program = %q ]]):format(wrapper))

local TEXT = "int f() {\n  int x=1;\n  return x;\n}\nint g() {\n  int y=2;\n  return y;\n}\n"
local F_DONE = "int f() {\n    int x = 1;\n    return x;\n}\nint g() {\n  int y=2;\n  return y;\n}\n"
local ALL_DONE = "int f() {\n    int x = 1;\n    return x;\n}\nint g() {\n    int y = 2;\n    return y;\n}\n"
t.file(".project", "")
t.file(".clang-format", "BasedOnStyle: LLVM\nIndentWidth: 4\n")
local file = t.file("src/a.cpp", TEXT)

local function reset(text)
  t.lua(("local b = ned.buffer.current(); b:replace(0, b:len(), %q)"):format(text or TEXT))
  t.settle()
end

-- The selection ends at the next line's start. Its bad formatting must survive.
local ROWS = "int a(){return 1;}\nint b(){return 2;}\nint c(){return 3;}\n"
local ROW_A = "int a() { return 1; }\nint b(){return 2;}\nint c(){return 3;}\n"
local rows = t.file("src/rows.cpp", ROWS)
local function first_row(by)
  t.open(rows)
  reset(ROWS)
  t.eq(run "M-< C-SPC C-n M-x format.region RET", "Formatted 1 line with " .. by)
  t.eq(t.buffer("rows.cpp"), ROW_A, "the line after the region stays, with " .. by)
  t.open(file)
end

t.open "src/a.cpp"
t.eq(run "M-< C-n C-SPC C-n C-n M-x format.region RET", "Formatted 2 lines with clang-format-logged")
t.eq(t.buffer("a.cpp"), F_DONE, "f's body only")
t.ok(read(log) ~= "", "clang-format ran")
t.eq(run "M-< C-n C-SPC C-n C-n M-x format.region RET", "Already formatted (clang-format-logged)")
first_row "clang-format-logged"

t.lua [[ ned.opt.format.with = "server" ]]
reset()
t.eq(
  run "M-x format.buffer RET",
  "Formatted 4 lines with clang-format-logged; no language server formats this buffer"
)
t.eq(t.buffer("a.cpp"), ALL_DONE)
t.lua [[ ned.opt.format.with = "formatter" ]]

if not have "clangd" then
  print("format/format_with: the server's part skipped, no clangd installed")
  return
end

local tmp = t.file("tmp/.keep", ""):match("^(.*)[/\\]%.keep$")
t.lua(([[ for _, name in ipairs { "TMPDIR", "TMP", "TEMP" } do ned.env.set(name, %q) end ]]):format(tmp))
t.lua [[ ned.lsp.enable(true) ]]
wait_for(function()
  return t.lua [[ local s = ned.lsp.server(ned.buffer.current()); return s ~= nil and s.status == "running" ]]
end, "clangd")
reset()
t.file("clang-format.log", "")
t.eq(run "M-< C-n C-SPC C-n C-n M-x format.region RET", "Formatted 2 lines with clang-format-logged")
t.eq(t.buffer("a.cpp"), F_DONE)
t.ok(read(log) ~= "", "clang-format ran, not clangd")

t.lua [[ ned.option.set("format.with", "server", { mode = "cpp" }) ]]
reset()
t.file("clang-format.log", "")
t.eq(run "M-< C-n C-SPC C-n C-n M-x format.region RET", "Formatted 2 lines with clangd")
t.eq(t.buffer("a.cpp"), F_DONE, "clangd's region")
t.open(rows)
wait_for(function()
  return t.lua [[ local s = ned.lsp.server(ned.buffer.current()); return s ~= nil and s.status == "running" ]]
end, "clangd for rows.cpp")
first_row "clangd"
t.lua [[ ned.opt.prompt.command_layouts = { ["command.execute"] = "float" } ]]
reset()
t.eq(run "M-< C-n C-SPC C-n C-n M-x format.region RET", "Formatted 2 lines with clangd")
t.eq(t.buffer("a.cpp"), F_DONE, "clangd's region, from the floating M-x")
t.lua [[ ned.option.reset("prompt.command_layouts") ]]
t.eq(run "M-x format.buffer RET", "Formatted 2 lines with clangd")
t.eq(t.buffer("a.cpp"), ALL_DONE, "clangd's buffer")
t.eq(run "M-x format.buffer RET", "Already formatted (clangd)")
t.eq(read(log), "", "clang-format did not run")

t.lua [[ ned.option.reset("format.with", { mode = "cpp" }) ]]
t.lua [[ ned.opt.lsp.format_on_save = true ]]
reset()
t.keys "C-x C-s"
wait_for(function() return t.lua "return not ned.buffer.current().modified" end, "the save")
t.eq(read(file), ALL_DONE, "formatted before the save")
t.ok(read(log) ~= "", "by clang-format")
for i, command in ipairs { "echo", "printf '   '" } do
  local blank = t.file("bin/blank-" .. i, "#!/bin/sh\ncat >/dev/null\n" .. command .. "\n")
  t.proc.script(blank)
  t.lua(([[ ned.opt.format.clang_format_program = %q ]]):format(blank))
  local source = "// save " .. i .. "\n" .. TEXT
  reset(source)
  t.keys "C-x C-s"
  wait_for(function() return t.lua "return not ned.buffer.current().modified" end, "the save")
  t.eq(read(file), source, "blank formatter output leaves the saved source intact")
  t.eq(t.buffer("a.cpp"), source)
end
t.lua [[ ned.opt.lsp.format_on_save = false ]]

t.lua [[ ned.opt.format.clang_format_program = "ned-test-no-such-clang-format" ]]
reset()
t.eq(
  run "M-x format.buffer RET",
  "Formatted 4 lines with clangd; ned-test-no-such-clang-format is not installed (format.clang_format_program)"
)
t.eq(t.buffer("a.cpp"), ALL_DONE)

local ok, err = t.config(read(t.root() .. "/examples/settings/formatting.lua"))
t.ok(ok, err)
t.lua(([[ ned.opt.format.clang_format_program = %q ]]):format(wrapper))
t.lua [[ ned.option.set("format.with", "server", { mode = "cpp" }) ]]
reset()
t.file("clang-format.log", "")
t.eq(run "M-< C-n C-SPC C-n C-n M-x format.prefer_external RET", "Formatted 2 lines with clang-format-logged")
t.eq(t.buffer("a.cpp"), F_DONE, "the alias formats the region with clang-format")
t.ok(read(log) ~= "", "clang-format ran, not clangd")
t.lua [[ ned.option.reset("format.with", { mode = "cpp" }) ]]
