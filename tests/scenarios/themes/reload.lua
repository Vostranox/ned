-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Reload must see a new theme even when no filesystem event has arrived.
local t = ned.test
t.scheme "emacs"
local config = t.lua "return ned.dirs.config"
local path = t.file(config .. "/themes/dusk.toml", [[
[theme]
name = "dusk"
kind = "dark"
inherits = "nord"
]])
t.file(config .. "/init.lua", 'ned.opt.ui.theme = "dusk"\n')
t.keys "M-x settings.reload RET"
t.settle()
t.eq(t.lua "return ned.theme.current()", "dusk")
t.file(path, "[bad\n")
t.keys "M-x settings.reload RET"
t.settle()
t.eq(t.lua "return ned.theme.current()", "dusk", "a broken file keeps the last good definition")
