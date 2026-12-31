-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Named macros survive reload and nested replay. Saving one preserves other definitions.

local t = ned.test
t.area_keys()
t.config [[ ned.modal.initial_state { plain = "modeless" } ]]

local config = t.lua "return ned.dirs.config"
local w = t.file("w.txt", "a\nb\nc\nd\ne\n")
t.open(w)
t.lua [[ ned.modal.enter("modeless") ]]

t.keys "<f3> C-a x C-n <f4>"
t.expect_echo "Keyboard macro defined"
t.eq(t.lua "return ned.macro.last()", "C-a x C-n")
t.keys "C-x C-k n"
t.type "tag"
t.keys "RET"
t.expect_echo "Keyboard macro named macro.tag"

t.keys "M-x"
t.type "macro.tag"
t.keys "RET"
t.settle()
t.eq(t.buffer "w.txt", "xa\nxb\nc\nd\ne\n", "the recording and one run")
t.keys "C-u 2 M-x"
t.type "macro.tag"
t.keys "RET"
t.settle()
t.eq(t.buffer "w.txt", "xa\nxb\nxc\nxd\ne\n", "two rounds")

t.keys "C-x C-k b <f5>"
t.expect_echo "Keyboard macro bound to <f5>"
t.keys "<f5>"
t.settle()
t.eq(t.buffer "w.txt", "xa\nxb\nxc\nxd\nxe\n", "the key runs it")
t.keys "<f1> x"
t.type "macro.tag"
t.keys "RET"
local page = t.buffer "Help" or ""
t.ok(page:find("Keyboard macro: C-a x C-n", 1, true), page)
t.ok(page:find("<f5>", 1, true), page)

t.open(w)
t.keys "M-x"
t.type "macro.save"
t.keys "RET"
t.settle()
t.expect_echo_match "^Saved 1 keyboard macro in .*macros%.lua$"
t.lua [[
  ned.spawn(function()
    sibling_lock = ned.fs.stat(ned.dirs.config .. "/macros.lua.lock") ~= nil
    state_lock = false
    for _, entry in ipairs(ned.fs.list(ned.dirs.state)) do
      if entry.name:match("^macros%-%x+%.lock$") then state_lock = true end
    end
  end)
]]
t.settle()
t.eq(t.lua "return sibling_lock", false, "no lock in the configuration directory")
t.eq(t.lua "return state_lock", true, "macro writers lock the path in the state directory")
t.open(config .. "/macros.lua")
local saved = t.buffer "macros.lua" or ""
t.ok(saved:find('ned.macro.define("tag", "C-a x C-n", { key = "<f5>" })', 1, true), saved)

t.file(config .. "/macros.lua", saved .. 'ned.macro.define("shout", "C-e ! C-n", { key = "<f6>" })\n')
local function reload()
  t.keys "M-x"
  t.type "settings.reload"
  t.keys "RET"
  t.settle()
end
reload()
t.expect_messages "macros%.lua"
t.open(w)
t.lua [[ ned.window.current():set_selections({ 0 }) ]]
t.keys "<f6>"
t.settle()
t.eq(t.buffer "w.txt", "xa!\nxb\nxc\nxd\nxe\n", "the reloaded macro and its key")

t.keys "<f3> C-e y <f4>"
t.keys "C-x C-k C-n"
t.expect_echo "Macro: C-a x C-n"
t.keys "C-x C-k C-p"
t.expect_echo "Macro: C-e y"

local function save()
  t.keys "M-x"
  t.type "macro.save"
  t.keys "RET"
  t.settle()
end
t.file(config .. "/macros.lua", saved .. 'ned.macro.define("edit", "C-e ?")\nned.macro.define("other", "C-e .")\n')
reload()
t.expect_messages "macro `edit` skipped"
t.keys "C-x C-k n"
t.type "why"
t.keys "RET"
save()
t.open(config .. "/macros.lua")
saved = t.buffer "macros.lua" or ""
for _, line in ipairs {
  'ned.macro.define("tag", "C-a x C-n", { key = "<f5>" })',
  'ned.macro.define("edit", "C-e ?")',
  'ned.macro.define("other", "C-e .")',
  'ned.macro.define("why", "C-e y")',
} do
  t.ok(saved:find(line, 1, true), line .. " in " .. saved)
end
t.open(w)
local function doc(name)
  return t.lua(("local d = ned.command.describe(%q); return d and d.doc"):format(name))
end
t.eq(doc "macro.other", "Keyboard macro: C-e .", "the line after the failing one loaded")

t.lua [[
  ned.macro.define("twice", "C-a")
  ned.macro.define("twice", "C-e")
]]
t.eq(doc "macro.twice", "Keyboard macro: C-e")

t.keys "C-x C-k e C-a C-k"
t.type "C-e z"
t.keys "RET"
t.expect_echo "Keyboard macro edited"
t.lua [[ ned.window.current():set_selections({ 0 }) ]]
t.keys "<f4>"
t.settle()
t.eq(t.buffer "w.txt", "xa!z\nxby\nxc\nxd\nxe\n", "the edited macro")

t.lua [[ ned.window.current():set_selections({ 0 }) ]]
t.keys "<f3> <f5> y <f4>"
t.settle()
t.eq(t.buffer "w.txt", "xxa!z\nxyby\nxc\nxd\nxe\n", "recorded: <f5> then y")
t.keys "<f4>"
t.settle()
t.eq(t.buffer "w.txt", "xxa!z\nxxyby\nxyc\nxd\nxe\n", "replayed: macro.tag's keys, then y")
t.ok(not (t.buffer "Messages" or ""):find("cannot run inside", 1, true), "no refusal")

t.lua [[
  failing = false
  ned.command.define("test.maybe_fail", {
    doc = "Fail while `failing` is set.",
    run = function()
      if failing then
        error("failed on purpose")
      end
    end,
  })
  ned.keymap.set("global", "<f9>", "test.maybe_fail")
  ned.macro.define("stop", "C-e <f9>", { key = "<f6>" })
]]
t.lua [[ ned.window.current():set_selections({ 0 }) ]]
t.keys "<f3> <f6> q <f4>"
t.settle()
t.eq(t.buffer "w.txt", "xxa!zq\nxxyby\nxyc\nxd\nxe\n", "recorded: <f6> then q")
t.lua [[ failing = true ]]
t.keys "<f4>"
t.settle()
t.eq(t.buffer "w.txt", "xxa!zq\nxxyby\nxyc\nxd\nxe\n", "the failure on the named macro's last key stopped both")

local path = config .. "/macros.lua"
local function on_disk()
  local f = assert(io.open(path, "rb"))
  local contents = f:read("a")
  f:close()
  return contents
end
t.file(path, 'ned.macro.define("shared", "a", { key = "<f7>" })\n')
reload()
local newer = 'ned.macro.define("shared", "b", { key = "<f8>" })'
t.file(path, newer .. "\n")
t.keys "<f3> x <f4> C-x C-k n"
t.type "separate"
t.keys "RET"
save()
local merged = on_disk()
t.ok(merged:find(newer, 1, true), merged)
t.ok(merged:find('define("separate", "x")', 1, true), merged)
t.keys "<f3> c <f4> C-x C-k n"
t.type "shared"
t.keys "RET"
save()
t.expect_echo_match "shared changed on disk"
t.eq(on_disk(), merged, "competing changes keep the other editor's definition")
