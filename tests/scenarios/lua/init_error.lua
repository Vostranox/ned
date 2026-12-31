-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- An init.lua failure reports its location and traceback and rolls back its changes.

local t = ned.test
t.area_keys()
local ok, err = t.config [[
  ned.command.define("user.greet", {
    doc = "Insert a greeting at point.",
    run = function(cx) cx.buffer:insert("hello") end,
  })
  ned.keymap.set("global", "<f6>", "user.greet")
  ned.on("buffer.changed", function() end)
  error("broken configuration")
]]
t.eq(ok, false, "the unit failed")
t.ok(err:find("init.lua:7: broken configuration", 1, true), err)
t.expect_messages "^%[ned%]%[error%] init%.lua:7: broken configuration$"
t.expect_messages "^  stack traceback:"
t.expect_messages "^  rolled back: 1 command, 1 binding, 1 hook$"
t.expect_echo "[ned][error] Initialization failed with errors. Review Messages."
t.expect_screen "init_error"

t.keys "<f6>"
t.expect_echo "<f6> is undefined"
t.keys "M-x user.greet RET"
t.expect_echo_match "user%.greet.*not defined"
t.expect_text("scratch", "")
t.eq(t.lua "return ned.picker.session().input", "user.greet", "the rejected name stays in Run command")
t.keys "C-g"

local ok_local = t.config([[
  ned.command.define("user.greet", {
    doc = "Insert a greeting at point.",
    run = function(cx) cx.buffer:insert("from local.lua") end,
  })
  ned.keymap.set("global", "<f6>", "user.greet")
]], "local.lua")
t.ok(ok_local, "local.lua loads after a failed init.lua")
t.keys "<f6>"
t.expect_text("scratch", "from local.lua")
