-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Removing a Lua assignment must not revive the menu write it covered.
local t = ned.test
t.scheme "emacs"
local path = t.lua "return ned.dirs.config" .. "/init.lua"
local function reload(text)
  t.file(path, text)
  t.keys "M-x settings.reload RET"
  t.settle()
end

t.keys "M-x settings.menu RET o J a C-g C-g C-g"
t.eq(t.lua "return ned.opt.language.auto_install", true)
reload("ned.opt.language.auto_install = false")
t.eq(t.lua "return ned.opt.language.auto_install", true)
t.keys "M-x settings.menu RET o J a C-g C-g S"
t.expect_echo "No unsaved settings"
t.keys "C-g"
reload("")
t.eq(t.lua "return ned.opt.language.auto_install", false)
t.eq(t.lua [[return ned.option.info("language.auto_install", "global").source.kind]], "default")
