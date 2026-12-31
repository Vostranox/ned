-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The second toggle chooses the opposite of the new scheme's defaults.
local t = ned.test
t.scheme "emacs"
t.resize(120, 42)
t.keys "M-x settings.menu RET W o v p C-g C-g K n"
t.settle()
t.keys "C-g W o v p C-g C-g S y"
t.settle()
t.expect_echo_match "^Saved 3 settings to .*settings%.toml$"
local file = assert(io.open(t.lua("return ned.dirs.config") .. "/settings.toml", "r"))
local saved = file:read("a")
file:close()
t.ok(saved:find("key_hints = true", 1, true), saved)
t.ok(saved:find("persistent = false", 1, true), saved)
