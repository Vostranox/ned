-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "ned-adv360"
t.keys "M-x settings.menu RET v C-h C-h"
t.settle()
t.eq(t.lua "return ned.mode.current()", "help-page")
t.ok(t.buffer("Help"):find("settings.menu", 1, true), "describe the settings command")
t.eq(t.lua [[ return ned.keymap.lookup("q").cmd ]], "menu.resume")
t.keys "q"
t.settle()
t.ok(t.screen():find("Display", 1, true), t.screen())
