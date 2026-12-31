-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- requires: lua54 (`<close>`)

-- Anchors follow edits according to gravity, and spans and decorations retain their properties.

local t = ned.test
t.area_keys()
local ok, err = t.config [[
  ned.face.define("test.mark", { fg = "#ff0000" })
  b = ned.buffer.create{ name = "marks", text = "hello world\nsecond line\n" }
]]
t.ok(ok, err)

t.lua [[left = b:anchor(6) right = b:anchor(6, "right") b:insert(6, "big ")]]
t.eq(t.lua "return left.pos", 6, "left gravity stays before text inserted at it")
t.eq(t.lua "return right.pos", 10, "right gravity moves after it")
t.lua [[b:delete(0, 2)]]
t.eq(t.lua "return left.pos .. ' ' .. right.pos", "4 8", "anchors follow deletions")
t.eq(t.lua "return left.buffer == b and left ~= right", true)
t.eq(t.lua [[
  local closed
  do
    local scoped <close> = b:anchor(1)
    closed = scoped
    assert(scoped.pos == 1)
  end
  local done, e = pcall(function() return closed.pos end)
  return e.kind
]], "not_found", "a closed anchor is released")
t.eq(t.lua [[local ok = pcall(left.set, left, 0) return left.pos]], 0)
t.eq(t.lua [[
  local u = ned.buffer.create{ name = "utf8", text = "é" }
  local ok, e = pcall(u.anchor, u, 1)
  local a = u:anchor(2)
  local moved, e2 = pcall(a.set, a, 1)
  return tostring(ok) .. " " .. e.kind .. " " .. tostring(moved) .. " " .. e2.kind .. " " .. a.pos
]], "false invalid_argument false invalid_argument 2", "an anchor inside a character is refused")

t.lua [[b:set_span(0, 3, { face = "test.mark", read_only = true, field = "word", data = { n = 42 } })]]
t.eq(t.lua "local s = b:span_at(1) return s.face .. ' ' .. s.field .. ' ' .. s.data.n .. ' ' .. s.from .. '-' .. s.to",
  "test.mark word 42 0-3")
t.eq(t.lua "return b:span_at(5)", nil, "no properties past the span")
t.eq(t.lua [[local done, e = pcall(b.delete, b, 1, 2) return e.kind]], "read_only", "a read-only span refuses deletion")
t.eq(t.lua "return #b:spans()", 1)
t.lua [[b:clear_spans(0, 3, { "read_only" })]]
t.eq(t.lua "local s = b:span_at(1) return tostring(s.read_only) .. ' ' .. s.face", "nil test.mark")
t.lua [[b:delete(0, 1)]]
t.lua [[b:set_span(0, 2, { fg = "#00ff00", bg = "#000000" }) b:clear_spans(0, 2, { "fg" })]]
t.eq(t.lua "local s = b:span_at(0) return s and s.fg", nil, "`fg` names the literal colours")
t.lua [[b:clear_spans(0, b:len())]]
t.eq(t.lua "return b:span_at(0)", nil)

t.lua [[ns = ned.decor.namespace("test.decor", { priority = 50 })]]
t.eq(t.lua [[return ned.decor.namespace("test.decor").id == ns.id]], true, "namespaces are shared by name")
t.eq(t.lua [[
  local first = ned.decor.namespace("test.prio", { priority = 300 })
  local second = ned.decor.namespace("test.prio")
  second:set(b, { { from = 0, to = 1, face = "test.mark" } })
  return second.priority .. " " .. first:get(b)[1].priority
]], "300 300", "every handle of a namespace has its default priority")
t.eq(t.lua [[
  return ns:set(b, {
    { from = 0, to = 3, face = "test.mark" },
    { at_line = 1, eol = { { "note", "test.mark" } } },
    { at_line = 2, line_face = "test.mark", priority = 10 },
  }, { version = b.version })
]], true)
t.eq(t.lua "return #ns:get(b)", 3)
t.eq(t.lua "local d = ns:get(b, { lines = { 2, 2 } }) return #d .. ' ' .. d[1].kind .. ' ' .. d[1].priority", "1 line_face 10")
t.eq(t.lua "local d = ns:get(b, { lines = { 1, 1 } }) return d[1].priority .. ' ' .. d[2].kind .. ' ' .. d[2].text",
  "50 eol note", "the namespace's priority is the default")
t.eq(t.lua [[return ns:set(b, {}, { version = b.version - 1 })]], false, "a set for another version is dropped")
t.eq(t.lua "return #ns:get(b)", 3)
t.eq(t.lua "local e = ns.epoch ns:clear(b, { lines = { 1, 1 } }) return ns.epoch - e", 1)
t.eq(t.lua "return #ns:get(b)", 1, "clearing line 1 leaves line 2's decoration")
t.eq(t.lua [[local id = ns:add(b, { at = 2, inline = "ghost", data = "d" }) local d = ns:get(b, { within = { 2, 2 } })
  ns:remove(b, id) return d[1].text .. ' ' .. d[1].data .. ' ' .. #ns:get(b)]], "ghost d 1")
local refused = t.lua [[local ok, e = pcall(ns.set, ns, b, { { from = 0, to = 1, face = "no.such.face" } }) return e.kind]]
t.eq(refused, "not_found")
t.eq(t.lua [[local ok, e = pcall(ns.add, ns, b, { at = 1, inline = "x", view = "not a view" }) return e.kind]],
  "invalid_argument", "a `view` that is no view is refused")
t.eq(t.lua [[
  local id = ns:add(b, { at = 1, inline = "x", view = { id = ned.view.current().id } })
  local only_buffer = #ns:get(b, { within = { 1, 1 } })
  local d = ns:get(b, { within = { 1, 1 }, view = ned.view.current() })
  ns:remove(b, id)
  return only_buffer .. " " .. tostring(d[1].view == ned.view.current())
]], "0 true", "a view handle table names its view, whose own decorations `view` lists")
t.eq(t.lua [[local ok, e = pcall(ns.set, ns, b, {}, { lines = { math.mininteger, 1 } }) return e.kind]],
  "invalid_argument")
t.eq(t.lua [[local ok, e = pcall(ns.add, ns, b, { at_line = math.mininteger, line_face = "test.mark" }) return e.kind]],
  "invalid_argument")

t.eq(t.lua [[
  local kinds = ned.decor.namespace("test.kinds")
  kinds:set(b, {
    { from = 0, to = 2, overlay = "OV" },
    { from = 2, to = 3, conceal = "*" },
    { from = 3, to = 4, conceal = true },
    { at_line = 2, fold = "..." },
    { at_line = 1, virtual_lines = { "above it", { { "styled", "test.mark" } } }, above = true },
    { at = 1, inline = "ghost", side = "before" },
    { at_line = 1, fringe = "double_arrow", face = "test.mark", fringe_side = "right" },
    { from = 0, to = 1, face = "test.mark", height = 150 },
  })
  local seen = {}
  for _, d in ipairs(kinds:get(b)) do seen[#seen + 1] = d.kind .. "=" .. tostring(d.text) end
  table.sort(seen)
  return table.concat(seen, " ")
]], "conceal=* conceal=nil fold=... fringe=nil inline=ghost overlay=OV sized=nil virtual_lines=above it\nstyled")
local mixed = t.lua [[local ok, e = pcall(ns.add, ns, b, { at = 0, eol = "x", overlay = "y" }) return e.message]]
t.ok(mixed:find("an item shows one thing", 1, true), mixed)

