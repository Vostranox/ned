-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The guide's init.lua bindings open recent files and the buffer switcher.

local t = ned.test
t.scheme(t.lua [[ return ned.opt.keys.scheme ]])
local function command(key)
  return t.lua(("return ned.keymap.lookup(%q).cmd"):format(key))
end

local ok, err = t.config(t.guide_snippet("keys", "Change a few keys in init.lua"))
t.ok(ok, err)
t.settle()
t.eq(command("q"), "file.recent")
t.eq(command("SPC !"), "buffer.switch")

t.keys "q"
t.expect_echo "No recent files"
t.keys "SPC !"
t.ok(t.lua [[ return ned.picker.session() ~= nil ]])
