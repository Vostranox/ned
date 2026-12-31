-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Deleting a macro restores its former key binding and preserves concurrent edits.

local t = ned.test
t.area_keys()
t.config [[
  ned.modal.initial_state { plain = "modeless" }
  ned.keymap.set("global", "<f6>", "buffer.revert")
]]

local config = t.lua "return ned.dirs.config"
local w = t.file("w.txt", "a\nb\nc\n")
t.open(w)
t.lua [[ ned.modal.enter("modeless") ]]

local function run(name)
  t.keys "M-x"
  t.type(name)
  t.keys "RET"
  t.settle()
end
local function named(keys, name)
  t.keys("<f3> " .. keys .. " <f4>")
  t.keys "C-x C-k n"
  t.type(name)
  t.keys "RET"
end
local function delete(name)
  t.keys "C-x C-k k"
  t.type(name)
  t.keys "RET"
  t.settle()
end
local function on_key(keys)
  return t.lua(("return ned.keymap.lookup(%q).cmd"):format(keys))
end
local function defined(name)
  return t.lua(("return ned.command.describe(%q) ~= nil"):format(name))
end
local function saved()
  t.lua [[ ned.spawn(function() saved = ned.fs.read(ned.dirs.config .. "/macros.lua") end) ]]
  t.settle()
  return t.lua "return saved" or ""
end

named("C-a x C-n", "tag")
t.keys "C-x C-k b 1"
t.expect_echo "Keyboard macro bound to C-x C-k 1"
named("C-e !", "keep")
t.keys "C-x C-k b <f6> y"
t.expect_echo "Keyboard macro bound to <f6>"
run "macro.save"
t.expect_echo_match "^Saved 2 keyboard macros in .*macros%.lua$"

local recorded = t.buffer "w.txt"

t.lua [[ ned.opt.prompt.layout = "list" ]]
t.keys "C-x C-k k"
t.settle()
local screen = t.screen()
t.ok(screen:find("tag%s+C%-a x C%-n%s+C%-x C%-k 1%s*\n"), screen)
t.ok(screen:find("keep%s+C%-e !%s+<f6>%s*\n"), screen)
t.keys "C-g"

local before = saved()
t.keys "C-x C-k k"
t.type "tag"
t.settle()
local changed = before:gsub("C%-a x C%-n", "C-a z C-n")
t.file(config .. "/macros.lua", changed)
t.keys "RET"
t.settle()
t.expect_echo "Keyboard macro tag changed on disk"
t.eq(saved(), changed, "the newer definition stays")
t.eq(on_key "C-x C-k 1", "macro.tag", "the live command stays bound")
t.file(config .. "/macros.lua", before)

delete "tag"
t.expect_echo "Deleted macro tag (C-x C-k 1)"
t.eq(defined "macro.tag", false, "the command is gone")
t.eq(on_key "C-x C-k 1", nil, "the key runs nothing")
local text = saved()
t.ok(not text:find('"tag"', 1, true), text)
t.ok(text:find('ned.macro.define("keep", "C-e !", { key = "<f6>" })', 1, true), text)

delete "keep"
t.expect_echo "Deleted macro keep (<f6>)"
t.eq(on_key "<f6>", "buffer.revert", "init.lua's binding is back")
text = saved()
t.ok(text:find("^%-%- Keyboard macros saved by `macro.save`"), text)
t.ok(not text:find("ned.macro.define", 1, true), text)

t.file(config .. "/macros.lua", text .. 'ned.macro.define("shout", "C-e ? C-n", { key = "<f7>" })\n')
run "settings.reload"
t.eq(on_key "<f7>", "macro.shout", "the reload defined it")
delete "shout"
t.expect_echo "Deleted macro shout (<f7>)"
t.eq(on_key "<f7>", nil)
run "settings.reload"
t.eq(defined "macro.shout", false, "the reload left it out")
t.eq(t.buffer "w.txt", recorded, "no macro ran since the recordings")

t.keys "C-x C-k k"
t.settle()
t.expect_echo "No named macros"

named("C-a", "first")
t.keys "C-x C-k b <f5> C-x C-k b <f6> y"
named("C-e", "second")
t.keys "C-x C-k b <f5>"
run "macro.save"
run "settings.reload"
t.eq(on_key "<f5>", "macro.second")
t.eq(on_key "<f6>", "macro.first")
t.keys "C-u C-x C-k b first RET <f7>"
run "macro.save"
t.expect_echo_match "^Saved 2 keyboard macros"
run "settings.reload"
t.eq(on_key "<f7>", "macro.first")
delete "first"
t.eq(defined "macro.first", false)
t.eq(on_key "<f5>", "macro.second")
delete "second"

named("C-e x", "moving")
run "macro.save"
local old = saved()
t.keys "C-x C-k k"
t.type "moving"
t.settle()
t.lua [[ ned.macro.define("moving", "C-e z") ]]
t.keys "RET"
t.settle()
t.eq(saved(), old, "the saved definition stays")
t.ok(defined "macro.moving", "the replacement command stays")

local path = config .. "/macros.lua"
local bytes = "-- \255\n" .. saved()
local out = assert(io.open(path, "wb"))
out:write(bytes)
out:close()
named("C-a q", "utf")
for _, cmd in ipairs { "macro.save", "macro.delete" } do
  run(cmd)
  local file = assert(io.open(path, "rb"))
  t.eq(file:read("a"), bytes, "invalid input is preserved")
  file:close()
  t.ok(defined("macro.utf"), "a failed write keeps the live definition")
end
