-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Lua keymaps resolve command handles, prefix references and conditional bindings.

local t = ned.test
t.area_keys()
local ok, err = t.config [[
  ned.command.define("user.a", { doc = "Insert a.", run = function(cx) cx.buffer:insert("a") end })
  ned.command.define("user.b", { doc = "Insert b.", run = function(cx) cx.buffer:insert("b") end })
  handle = ned.keymap.set("global", "C-c a", "user.a")
  ned.keymap.set_many("my-prefix", { ["x"] = "user.a", ["y"] = "user.b" })
  ned.keymap.set("global", "C-c p", ned.keymap.ref("my-prefix"))
  allowed = false
  ned.keymap.set("global", "C-c w", {
    cmd = "user.b",
    when = function(ctx)
      seen = {
        keys = ctx.keys,
        mode = type(ctx.mode),
        state = type(ctx.state),
        buffer = ctx.buffer.name,
        view = ctx.view ~= nil,
        cursors = ctx.cursors,
        region = ctx.region_active,
        prefix = ctx.prefix,
      }
      return allowed and ctx.keys == "C-c w"
    end,
  })
  ned.keymap.set("global", "C-c u", "undefined")
  child = ned.keymap.define("child", { doc = "A child map.", parents = { "my-prefix" } })
]]
t.ok(ok, err)

t.keys "C-c a"
t.expect_text("scratch", "a")
t.keys "C-c p x C-c p y"
t.expect_text("scratch", "aab")
t.eq(t.lua [[return ned.keymap.lookup("C-c p y").cmd]], "user.b")
t.eq(t.lua [[return ned.keymap.lookup("C-c p").prefix]], true)
t.eq(t.lua [[return ned.keymap.lookup("C-c a").class]], "user")
t.eq(t.lua [[return ned.keymap.lookup("C-c a").layer]], "global")

t.keys "C-c w"
t.expect_echo "C-c w is undefined"
t.eq(t.lua [[return seen.keys .. " " .. seen.mode .. " " .. seen.state .. " " .. seen.buffer]],
  "C-c w string string scratch", "the predicate reads the key's context")
t.eq(t.lua [[return tostring(seen.view) .. " " .. seen.cursors .. " " .. tostring(seen.region)]], "true 1 false")
t.eq(t.lua [[return seen.prefix]], nil, "no prefix argument")
t.lua "allowed = true"
t.keys "C-c w"
t.expect_text("scratch", "aabb")
t.keys "C-u C-c w"
t.eq(t.lua [[return seen.prefix]], 4, "the argument typed for the key")
t.expect_text("scratch", "aabbb")

t.eq(t.lua [[return table.concat(ned.keymap.where_is("user.a"), ", ")]], "C-c a, C-c p x")
t.eq(t.lua [[local b, class = ned.keymap.get("global", "C-c a"); return b .. "/" .. class]], "user.a/user")
t.eq(t.lua [[return ned.keymap.get("child", "x")]], nil, "get reads the map alone")
t.eq(t.lua [[return tostring(child)]], "keymap child")
t.eq(t.lua [[return ned.keymap.get("global", "C-c u")]], "undefined")
t.eq(t.lua [[return ned.keymap.lookup("C-c u").undefined]], true)
t.eq(
  t.lua [[local d = ned.keymap.describe("my-prefix"); return #d .. " " .. d[1].keys .. "=" .. d[1].binding]],
  "2 x=user.a"
)

t.lua "handle:remove()"
t.keys "C-c a"
t.expect_echo "C-c a is undefined"

local ok, err = t.config [[
  by_ref = ned.keymap.define("by-ref", { doc = "A map named by its ref." })
  ned.keymap.set(by_ref, "x", "user.a")
  ned.keymap.set_many(by_ref, { ["y"] = "user.b" })
  ned.keymap.set("global", "C-c r", by_ref)
]]
t.ok(ok, err)
t.eq(t.lua [[local b, class = ned.keymap.get(by_ref, "x"); return b .. "/" .. class]], "user.a/user")
t.eq(t.lua [[return #ned.keymap.describe(by_ref)]], 2)
t.keys "C-c r y"
t.expect_text("scratch", "aabbbb")
