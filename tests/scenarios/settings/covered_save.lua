-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A Lua evaluation covers each pending change until the buffer is evaluated again.
local t = ned.test
t.scheme "emacs"
for _, value in ipairs { true, false } do
  t.open(t.file(value and "save.lua" or "reset.lua", "ned.opt.language.auto_install = false\n"))
  t.keys "M-x settings.menu RET o J a C-g C-g C-g"
  t.eq(t.lua "return ned.opt.language.auto_install", value)
  t.keys "M-x lua.eval_buffer RET"
  t.settle()
  t.eq(t.lua [[return ned.option.info("language.auto_install", "global").source.kind]], "unit")
  t.keys "M-x settings.save RET y"
  t.settle()
  t.expect_echo_match "^Saved 1 setting"
  t.eq(t.lua "return ned.opt.language.auto_install", false, "the Lua assignment still holds")
  t.lua [[ ned.buffer.current():insert(0, "-- ") ]]
  t.keys "M-x lua.eval_buffer RET"
  t.settle()
  t.eq(t.lua "return ned.opt.language.auto_install", value, "unloading reveals the saved choice")
end
t.eq(t.lua [[return ned.option.info("language.auto_install", "global").source.kind]], "default")
