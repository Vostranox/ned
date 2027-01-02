-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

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

-- The window can still exist but show an entirely different file after a
-- hook. The original command must not use the new file's cursors.
t.lua [[ned.keymap.set("global", "<f7>", "edit.comment_line")]]
for i, key in ipairs { "DEL", "X", "<f7>" } do
  local other, original = "other" .. i .. ".rs", "source" .. i .. ".rs"
  t.open(t.file(other, "keep these words\n"))
  t.open(t.file(original, "original\n"))
  t.lua(([[
    ned.view.current():set_selections({2, 5})
    ned.on("command.pre", function()
      local v = ned.view.current()
      v:set_buffer(ned.buffer.get(%q))
      v:set_selections({3, 8})
    end, {once=true})
  ]]):format(other))
  if key == "X" then t.type(key) else t.keys(key) end
  t.settle()
  t.eq(t.lua "return ned.buffer.current().name", other, "the hook switched buffers")
  t.expect_text(other, "keep these words\n", key)
  t.expect_text(original, "original\n", key)
end

-- A Lua body can leave the buffer after earlier cursors have edited it.
-- Roll back even the replaced regions and keep both files' own cursors.
t.open(t.file("destination.txt", "ok"))
t.open(t.file("original.txt", "abc def ghi"))
t.lua [[
  visits = 0
  ned.command.define("test.switch_each", {
    doc = "Switch buffers at the second cursor.",
    delsel = "replace",
    each = function(_, sel)
      visits = visits + 1
      sel:insert("X")
      if sel.index == 2 then
        local v = ned.view.current()
        v:set_buffer(ned.buffer.get("destination.txt"))
        v:set_selections({1})
      end
    end,
  })
  ned.keymap.set("global", "<f8>", "test.switch_each")
  ned.view.current():set_selections({0, {mark=4, head=7}, {mark=8, head=11}}, {region="active"})
]]
t.keys "<f8>"
t.settle()
t.eq(t.lua "return visits", 2, "no more bodies after leaving the buffer")
t.expect_text("original.txt", "abc def ghi")
t.expect_text("destination.txt", "ok")
t.eq(t.lua "return ned.buffer.current().name", "destination.txt")
local dest = t.lua "return ned.view.current():selections()"
t.eq(#dest, 1)
t.eq(dest[1].head, 1)
t.lua [[ned.view.current():set_buffer(ned.buffer.get("original.txt"))]]
local restored = t.lua "return ned.view.current():selections()"
t.eq(#restored, 3)
t.eq(restored[1].head, 0)
t.eq(restored[2].mark, 4)
t.eq(restored[2].head, 7)
t.eq(restored[3].mark, 8)
t.eq(restored[3].head, 11)
