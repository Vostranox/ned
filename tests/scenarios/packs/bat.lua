-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- Edit batch comments before the grammar loads. Once it loads, find both labels in the picker.

local t = ned.test
t.config [[
  ned.keymap.set("global", "<f11>", "edit.comment_line")
  ned.keymap.set("global", "<f12>", "symbol.pick_project")
]]

local root = t.root()
local made = t.ext("proc", "run", "sh", root .. "/tests/scenarios/packs/fixture.sh",
  root, root .. "/target/pack-scenarios", "batch")
t.eq(made.code, 0, made.stderr)
local sources = {}
for name, url, rev in made.stdout:gmatch("(%S+) (%S+) (%S+)") do
  sources[#sources + 1] = ("[%q] = { git = %q, rev = %q }"):format(name, url, rev)
end
t.config(([[
  ned.opt.language.auto_install = true
  ned.option.set("language.grammar_dir", ned.dirs.data .. "/grammars")
  ned.option.set("language.grammar_sources", { %s })
]]):format(table.concat(sources, ", ")), "local.lua")

-- The build runs its programs as jobs, which a settle does not wait for.
local function wait_for(ready, what)
  for _ = 1, 1500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what)
end

local function at(pos)
  t.lua(("ned.view.current():set_selections({ %d })"):format(pos))
end

local function head()
  return t.lua "return ned.view.current():selections()[1].head"
end

local function text()
  return t.lua "local b = ned.buffer.current(); return b:text(0, b:len())"
end

for _, name in ipairs { "x/build.bat", "x/setup.cmd", "x/run.btm", "x/INSTALL.BAT" } do
  t.eq(t.lua(("return ned.language.detect(%q)"):format(name)), "batch", name)
end

local lines = "echo one\n\necho two\nREM upper\nrem lower\n:: colons\n"
t.file("edit.cmd", lines)
t.open("edit.cmd")
t.settle()
t.eq(t.lua "return ned.mode.current()", "bat")
t.eq(t.lua "return ned.language.of()", "batch")
at(9)
t.keys "M-;"
t.eq(text(), "echo one\nrem \necho two\nREM upper\nrem lower\n:: colons\n", "M-; on a blank line")
t.eq(head(), 13, "point after the comment starter")
t.lua "ned.view.current():set_selections({ { head = 23, mark = 0 } }, { region = 'active' })"
t.keys "M-;"
t.eq(text(), "rem echo one\nrem rem \nrem echo two\nREM upper\nrem lower\n:: colons\n", "M-; over a region")
at(37)
t.keys "<f11>"
t.eq(text(), "rem echo one\nrem rem \nrem echo two\nupper\nrem lower\n:: colons\n", "REM taken off as rem is")
t.keys "<f11>"
t.eq(text(), "rem echo one\nrem rem \nrem echo two\nupper\nlower\n:: colons\n", "and rem")
t.keys "<f11>"
t.eq(text(), "rem echo one\nrem rem \nrem echo two\nupper\nlower\ncolons\n", "and ::")

t.file("at.cmd", "@rem at\nrem\necho x\n")
t.open("at.cmd")
t.settle()
t.keys "<f11>"
t.eq(text(), "at\nrem\necho x\n", "@rem taken off")
t.keys "<f11>"
t.eq(text(), "at\n\necho x\n", "and a bare rem")

local sample = t.ext("proc", "run", "cat", root .. "/tests/data/languages/batch/sample.bat")
t.eq(sample.code, 0, sample.stderr)
t.file("sample.bat", sample.stdout)
t.open("sample.bat")
wait_for(function()
  return t.lua 'return ned.language.get("batch").grammar' ~= nil
end, "batch's grammar")
t.settle()

t.lua [[
  ned.spawn(function()
    local out = {}
    for _, tag in ipairs(ned.syntax.tags()) do out[#out + 1] = tag.name .. ":" .. tag.kind end
    tag_names = table.concat(out, " ")
  end)
]]
t.settle()
t.eq(t.lua "return tag_names", "greet:function done:function")
t.lua [[ ned.opt.prompt.layout = "float" ]]
t.keys "<f12>"
local picker = t.buffer("picker") or ""
t.ok(picker:find("greet", 1, true) and picker:find("done", 1, true), picker)
t.ok(not picker:find("NAME", 1, true), "no variables: " .. picker)
t.keys "C-g"
