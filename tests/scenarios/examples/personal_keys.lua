-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The guide's named layout inherits, replaces and hides parent bindings.

local t = ned.test
t.scheme(t.lua [[ return ned.opt.keys.scheme ]])
local function command(key)
  return t.lua(("return ned.keymap.lookup(%q).cmd"):format(key))
end

t.open(t.file("notes.txt", "recent file\n"))
local keys = t.lua "return ned.dirs.config" .. "/keys/"
t.file(keys .. "mine.lua", t.guide_snippet("keys", "Give your layout a name"))
local ok, err = t.config(t.guide_snippet("keys", "Select your layout in init.lua"))
t.ok(ok, err)
t.settle()
t.eq(t.lua [[ return require("ned.layouts").active() ]], "mine")
t.ok(t.lua [[ return #ned.keymap.where_is("move.down") > 0 ]], "inherited from Advantage360")
t.eq(command("q"), "file.recent", "the child's replacement")
t.eq(t.lua [[ return ned.keys.describe("normal", "x").binding ]], false, "the parent's cut key is hidden")
local row = t.lua [[ return ned.keys.describe("normal", "q") ]]
t.eq(row.class, "scheme")
t.ok(row.file:find("/keys/mine.lua", 1, true), row.file)
t.keys "q"
t.ok(t.lua [[ return ned.picker.session() ~= nil ]])
t.keys "C-g"
