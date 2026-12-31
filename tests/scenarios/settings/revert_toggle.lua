-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Undoing a menu edit restores both scheme defaults and explicit settings.
local t = ned.test
t.scheme "emacs"
t.resize(120, 42)
t.keys "M-x settings.menu RET W W o v p p C-g C-g K n"
t.settle()
t.eq(t.lua "return ned.opt.keys.key_hints", false)
t.eq(t.lua "return ned.opt.server.persistent", true)
t.keys "C-g W W o v p p C-g C-g K e"
t.settle()
t.eq(t.lua "return ned.opt.keys.key_hints", true)
t.eq(t.lua "return ned.opt.server.persistent", false)
t.keys "C-g S"
t.expect_echo "No unsaved settings"
t.keys "C-g"

t.config [[ ned.opt.keys.key_hints = true ]]
t.keys "M-x settings.menu RET W W K n"
t.settle()
t.eq(t.lua "return ned.opt.keys.key_hints", true)
t.eq(t.lua [[ return ned.option.info("keys.key_hints", "global").source.kind ]], "unit")
