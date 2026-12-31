-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.file(t.lua "return ned.dirs.config" .. "/keys/mistyped.lua", [[
return { inherits = "emacs", maps = { global = {
  f5 = "file.recent",
} } }
]])
t.scheme "emacs"
local function refused(code, message)
  local ok, err = t.config(code)
  t.eq(ok, false)
  t.ok(err:find("init.lua:1:", 1, true) and err:find(message, 1, true), err)
end

refused('ned.keys.set("global", "f5", "file.recent")',
  '"f5" is not a key: write "<f5>", or "f 5" for f and then 5')
refused('ned.keymap.set("global", "C-c Enter", "file.recent")', '"Enter" is not a key: write "RET"')
refused('ned.keymap.set_many("global", { ["<f25>"] = "file.find", ["ctrl-s"] = "file.recent" })',
  '"ctrl-s" is not a key: write "C-s"')
t.eq(t.lua [[return ned.keymap.get("global", "<f25>")]], nil)

t.lua [[
  local old = ned.keymap.set_maps({ global = { ["<f9>"] = "move.left" } })
  local first = ned.keys.describe("global", "<f9>")
  local later = ned.keys.set("global", "<f9>", "move.right")
  local before = ned.keys.describe("global", "<f9>")
  local ok, err = pcall(ned.keymap.set_maps, { global = { f5 = "file.find" } }, old)
  assert(not ok and tostring(err):find('"f5" is not a key', 1, true))
  local function check(expected, command)
    local row = ned.keys.describe("global", "<f9>")
    assert(ned.keymap.lookup("<f9>").cmd == command)
    assert(row.file == "t.lua" and row.line and row.line == expected.line)
  end
  check(before, "move.right")
  later:remove()
  check(first, "move.left")
  old:remove()
]]

t.lua [[ned.opt.keys.scheme = "mistyped"]]
t.settle()
t.eq(t.lua [[return require("ned.layouts").active()]], "emacs")
t.ok(t.echo():find('mistyped%.lua:2:.*"f5" is not a key'), t.echo())
t.keys "fEc"
t.expect_text("scratch", "fEc")
t.lua [[ned.keys.set("global", "f 5", "file.recent")]]
t.eq(t.lua [[return ned.keymap.lookup("f 5").cmd]], "file.recent")
