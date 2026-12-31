-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Core events reach Lua subscribers, including hooks registered during a reload.

local t = ned.test
t.area_keys()
local file = t.file("notes.txt", "one\n")
local ok, err = t.config [[
  fired = {}
  local names = {
    "buffer.created", "buffer.changed", "buffer.pre_save", "buffer.saved", "buffer.mode_changed",
    "buffer.killed", "mode.enabled", "mode.disabled", "command.pre", "command.post",
    "view.selection_changed", "view.visible_range", "layout.changed", "focus.changed",
    "option.changed:notify.timeout_ms", "config.reloaded",
  }
  for _, name in ipairs(names) do
    ned.on(name, function() fired[name] = (fired[name] or 0) + 1 end)
  end
  ned.on("buffer.kill_query", function() asked = (asked or 0) + 1 return true end)
  ned.mode.define_minor("test-minor", { lighter = "T" })
  ned.command.define("test.minor", {
    doc = "Turn the test minor mode on, then off.",
    run = function(cx) cx.buffer:minor("test-minor", true) cx.buffer:minor("test-minor", false) end,
  })
  ned.command.define("test.kill", {
    doc = "Kill the buffer `scratch2`, asking its kill hooks.",
    run = function() ned.buffer.get("scratch2"):kill() end,
  })
  ned.keymap.set("global", "<f5>", "test.minor")
  ned.keymap.set("global", "<f6>", "test.kill")
]]
t.ok(ok, err)
local count = function(name) return t.lua(("return fired[%q] or 0"):format(name)) end

t.type "a"
t.ok(count("buffer.changed") >= 1, "typing changed the buffer")
t.ok(count("command.pre") >= 1 and count("command.post") >= 1, "a key's command ran with its hooks")
t.ok(count("view.selection_changed") >= 1, "the head moved")
t.ok(count("view.visible_range") >= 1, "a view showed its lines")

t.keys "<f5>"
t.eq(count("mode.enabled"), 1, "the minor mode turned on")
t.eq(count("mode.disabled"), 1, "and off")

t.open(file)
t.ok(count("buffer.created") >= 1, "the visit made a buffer")
t.ok(count("buffer.mode_changed") >= 1, "its mode was activated")
t.type "two "
t.keys "C-x C-s"
t.eq(count("buffer.pre_save"), 1, "the save asked first")
t.eq(count("buffer.saved"), 1, "then saved")

t.keys "C-x 2"
t.ok(count("layout.changed") >= 1, "the split changed the layout")
t.keys "C-x o"
t.ok(count("focus.changed") >= 1, "the other window got the focus")

t.lua [[ ned.buffer.create { name = "scratch2" } ]]
local killed = count("buffer.killed")
t.keys "<f6>"
t.settle()
t.eq(t.lua "return asked", 1, "the kill asked its query first")
t.eq(count("buffer.killed"), killed + 1, "then the buffer went")

t.lua "ned.opt.notify.timeout_ms = 2500"
t.eq(count("option.changed:notify.timeout_ms"), 1, "the option's subscribers heard it")

t.keys "M-x settings.reload RET"
t.settle()
t.eq(count("config.reloaded"), 1, "the reload fired its event")
