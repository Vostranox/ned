-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Key files resolve command handles at load time and register function bindings as anonymous commands.

local t = ned.test
t.scheme "ned-adv360"

local ok, err = t.config([[
local handles = ned.cmd.edit
ned.keymap.global("C-c u", handles.kill_wrod)
]], "init.lua")
t.eq(ok, false, "the load fails")
t.ok(err:find("init.lua:2: no command `edit.kill_wrod`", 1, true), err)
ok, err = t.config("local nothing = ned.cmd.nowhere\n", "init.lua")
t.ok(err:find("init.lua:1: no command `nowhere`", 1, true), err)

ok, err = t.config([[
ned.keymap.global("C-c k", ned.cmd.edit.kill_word:with { prefix = -1 })
ned.keymap.set("global", "C-c w", ned.cmd.edit.kill_word)
ned.keymap.global("C-c s", "edit.kill_word")
ned.keymap.global("C-c l", function()
  ned.message("the lambda ran")
end)
ned.command.define("user.kill_back", {
  doc = "Kills a word back through its handle.",
  run = function() ned.cmd.edit.kill_word { prefix = -1 } end,
})
ned.keymap.global("C-c b", ned.cmd.user.kill_back)
ned.command.define("user.kill_back_value", {
  doc = "Kills a word back through a call value.",
  run = function()
    local back = ned.cmd.edit.kill_word:with { prefix = -1 }
    back()
  end,
})
ned.keymap.global("C-c v", ned.cmd.user.kill_back_value)
ned.command.define("user.kill_two_back", {
  doc = "Kills two words back through a call value.",
  run = function() ned.cmd.edit.kill_word:with { prefix = -1 } { prefix = 2 } end,
})
ned.keymap.global("C-c t", ned.cmd.user.kill_two_back)
]], "init.lua")
t.ok(ok, err)

t.eq(t.lua [[ return ned.cmd.edit.kill_word.name ]], "edit.kill_word")
t.eq(t.lua [[ return tostring(ned.cmd.edit.kill_word:with { prefix = -1 }) ]], "ned.cmd.edit.kill_word:with{…}")
t.eq(t.lua [[ return ned.keymap.get("global", "C-c k").prefix ]], -1, "the call value's scale is the binding's")
t.eq(t.lua [[ return ned.keymap.get("global", "C-c w") ]], "edit.kill_word", "a handle binds its command")

local function text()
  return t.lua [[ return ned.buffer.current():text() ]]
end

t.open(t.file("words.txt", "one two three four five\n"))
local function point_at(pos)
  t.lua(("ned.view.current():set_selections({ %d })"):format(pos))
end

point_at(23)
t.keys "C-c k"
t.eq(text(), "one two three four \n", "prefix = -1 kills a word back")
t.keys "C-2 C-c k"
t.eq(text(), "one two \n", "and scales a typed prefix")
point_at(0)
t.keys "C-c w"
t.eq(text(), " two \n", "the plain handle kills forward")
t.keys "C-c s"
t.eq(text(), " \n", "strings keep working")

t.open(t.file("more.txt", "alpha beta\n"))
point_at(10)
t.keys "C-c b"
t.settle()
t.eq(text(), "alpha \n", "a handle called in a command's task runs its command")

t.keys "C-c l"
t.eq(t.echo(), "the lambda ran")
t.eq(t.lua [[ return ned.keymap.lookup("C-c l").cmd ]], "lambda@init.lua:4")
t.keys "<f1> k C-c l"
local help = t.buffer("Help") or ""
t.ok(help:find("C-c l runs the command lambda@init.lua:4", 1, true), help)

t.open(t.file("value.txt", "one two three four\n"))
point_at(18)
t.keys "C-c v"
t.settle()
t.eq(text(), "one two three \n", "a call value called kills a word back")
t.keys "C-c t"
t.settle()
t.eq(text(), "one \n", "and scales the call's prefix argument")

local commands = t.lua [[ return #ned.command.list() ]]
t.lua [[
  for _ = 1, 300 do
    ned.keymap.set("global", "C-c z", function() end):remove()
  end
]]
t.eq(t.lua [[ return #ned.command.list() ]], commands, "a removed binding's command goes with it")
t.eq(t.lua [[ return ned.keymap.lookup("C-c z").cmd ]], nil)
local bound = t.lua [[
  local kept = ned.keymap.set("global", "C-c z", function() ned.message("kept") end)
  return ned.keymap.lookup("C-c z").cmd
]]
t.ok(bound:match("^lambda@[^#]+$"), "the first name, free again: " .. bound)
t.eq(t.lua [[ return #ned.command.list() ]], commands + 1)
t.eq(t.lua [[
  local failed = 0
  for _, set in ipairs {
    function() ned.keymap.set("global", "C-c <nokey>", function() end) end,
    function() ned.keymap.set("global", "C-c y", { cmd = function() end, when = 42 }) end,
    function()
      ned.keymap.set_many("global", { ["C-c x"] = function() end, ["C-c <nokey>"] = "edit.kill_word" })
    end,
    function() ned.keymap.set_maps { global = { ["C-c x"] = function() end, ["C-c <nokey>"] = false } } end,
  } do
    if not pcall(set) then
      failed = failed + 1
    end
  end
  return failed
]], 4, "each binding is refused")
t.eq(t.lua [[ return #ned.command.list() ]], commands + 1, "a refused binding leaves no command")
t.eq(t.lua [[ return ned.keymap.lookup("C-c x").cmd ]], nil, "a refused set_many binds none of its keys")
