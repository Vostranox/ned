-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Failed configuration loads roll back all registrations.

local t = ned.test
t.area_keys()
t.lua [[
  ned.spawn(function()
    ned.fs.write(ned.dirs.config .. "/lua/user/rolled.lua", "loaded_rolled = true return {}",
      { create_parents = true })
  end)
]]
t.settle()
local before = t.lua [[
  return table.concat({
    #ned.popup.rules(), ned.opt.notify.timeout_ms, tostring(ned.face.get("region").bg), #ned.theme.list(),
    #ned.mode.list(),
  }, " ")
]]

local ok, err = t.config [[
  ned.command.define("user.greet", { doc = "Insert a greeting.", run = function(cx) cx.buffer:insert("hi") end })
  ned.keymap.set("global", "<f6>", "user.greet")
  ned.keymap.define("user.map", { doc = "A user map." })
  ned.keymap.set("user.map", "a", "user.greet")
  ned.keymap.set("global", "<f7>", ned.keymap.ref("user.map"))
  ned.keymap.set("user.layer", "<f8>", "user.greet")
  ned.keymap.layer { name = "user.layer", priority = 500, map = "user.layer" }
  ned.on("buffer.changed", function() changed_hook = true end)
  ned.option.define { name = "user.flag", type = ned.t.bool, default = false, doc = "A user flag." }
  ned.opt.user.flag = true
  ned.opt.notify.timeout_ms = 1234
  ned.face.define("user.face", { fg = "#ff0000" })
  ned.face.set("region", { bg = "#ff0000" })
  ned.theme.define("user-theme", { kind = "dark", inherits = "gruber-material-dark-intense", faces = {} })
  ned.mode.define_major("user-mode", { parent = "text", files = { "*.zzz" } })
  ned.mode.define_minor("user-minor", { lighter = "U" })
  ned.filetype.add { ext = "yyy", mode = "user-mode" }
  ned.modal.state { name = "user-state", cursor = "bar" }
  ned.popup.match { kind = "user" }
  ned.menu.define { name = "user.menu", title = "User", groups = { { title = "Do", { "g", "Greet", command = "user.greet" } } } }
  ned.timer.after(10, function() timer_fired = true end)
  ned.spawn(function() ned.sleep(10) task_ran = true end)
  ned.env.set("NED_ROLLBACK_TEST", "set by init.lua")
  require("user.rolled")
  error("broken configuration")
]]
t.eq(ok, false, "the unit failed")
t.ok(err:find("init.lua:25: broken configuration", 1, true), err)
t.expect_messages "^%[ned%]%[error%] init%.lua:25: broken configuration$"
t.expect_messages "^  rolled back: 1 command, 4 bindings, 1 hook, 2 tasks$"

t.advance(20)
local function gone(code, what)
  local message = t.lua(("return tostring(select(2, pcall(function() %s end)))"):format(code))
  t.ok(message ~= "nil" and message ~= "true", what .. " is gone: " .. message)
end
t.eq(t.lua "return ned.help.describe('command', 'user.greet')", nil, "the command is gone")
t.keys "<f6>"
t.expect_echo "<f6> is undefined"
t.keys "<f7>"
t.expect_echo "<f7> is undefined"
t.keys "<f8>"
t.expect_echo "<f8> is undefined"
t.eq(t.lua "return ned.keymap.get('user.map', 'a')", nil, "the map's binding is gone")
t.keys "x"
t.eq(t.lua "return changed_hook", nil, "the hook is gone")
t.eq(t.lua "return ned.help.describe('option', 'user.flag')", nil, "the option is gone")
t.eq(t.lua "return ned.help.describe('face', 'user.face')", nil, "the face is gone")
t.eq(t.lua "return ned.help.describe('mode', 'user-mode')", nil, "the major mode is gone")
t.eq(t.lua "return ned.help.describe('mode', 'user-minor')", nil, "the minor mode is gone")
gone("ned.modal.enter('user-state')", "the modal state")
gone("ned.menu.open('user.menu')", "the menu")
t.eq(t.lua "return timer_fired", nil, "the timer was stopped")
t.eq(t.lua "return task_ran", nil, "the task was cancelled")
t.eq(t.lua "return ned.env.get('NED_ROLLBACK_TEST')", nil, "the environment variable is unset")
t.eq(t.lua "return loaded_rolled", true, "the module ran")
t.eq(t.lua "return package.loaded['user.rolled']", nil, "the module left package.loaded")
local after = t.lua [[
  return table.concat({
    #ned.popup.rules(), ned.opt.notify.timeout_ms, tostring(ned.face.get("region").bg), #ned.theme.list(),
    #ned.mode.list(),
  }, " ")
]]
t.eq(after, before, "popup rules, the option value, the face override, the themes and the modes are as before")
t.file("notes.yyy", "text\n")
t.open "notes.yyy"
t.eq(t.lua "return ned.mode.current()", "text", "the file type rule is gone: plain text")
