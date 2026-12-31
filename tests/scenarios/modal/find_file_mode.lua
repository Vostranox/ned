-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A Lua mode's setup runs once the visited file's text is available.

local t = ned.test
t.area_keys()
t.config [[
  seen = {}
  ned.mode.define_major("test-ini", {
    parent = "text",
    files = { "*.ini" },
    setup = function(buf)
      seen.text = buf:text()
      seen.mode = ned.mode.current(buf)
    end,
    keymap = { ["C-c C-c"] = "test.where" },
  })
  ned.command.define("test.where", {
    doc = "Say which mode the command ran in.",
    run = function(cx) ned.message("in %s", ned.mode.current(cx.buffer)) end,
  })
  ned.filetype.add { ext = "cfg", mode = "test-ini" }
  ned.filetype.add { interpreter = "awk", mode = "test-awk" }
  ned.mode.define_major("test-awk", { parent = "code" })
  ned.language.define("objective-c", { display_name = "Objective C", injection = "obj-?c", injectable = false })
  ned.mode.define_major("test-objc", { parent = "code", language = "objective-c" })
]]

t.file("settings.ini", "[core]\nx = 1\n")
t.keys "C-x C-f"
t.type "settings.ini"
t.keys "RET C-c C-c"
t.expect_echo "in test-ini"
t.eq(t.lua "return seen.text", "[core]\nx = 1\n", "the setup saw the loaded text")
t.eq(t.lua "return seen.mode", "test-ini")

t.file("app.cfg", "[app]\n")
t.open "app.cfg"
t.eq(t.lua "return ned.mode.current()", "test-ini", "a file-type rule")

t.file("count", "#!/usr/bin/env awk -f\n{ n++ }\n")
t.open "count"
t.eq(t.lua "return ned.mode.current()", "test-awk", "the interpreter, through env")
t.eq(t.lua 'return ned.mode.derived_p(ned.buffer.current(), "code")', true)

for i, name in ipairs { "objective-c", "Objective C", "objc" } do
  t.open(t.file("header" .. i, "// -*- " .. name .. " -*-\n"))
  t.eq(t.lua "return ned.mode.current()", "test-objc", name)
end

t.file("plain.unknown", "?\n")
t.open "plain.unknown"
t.eq(t.lua "return ned.mode.current()", "text", "nothing matched: plain text")
