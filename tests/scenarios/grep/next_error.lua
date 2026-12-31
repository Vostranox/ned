-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Grep navigation previews matches without changing focus and visits them in the source buffer.

local t = ned.test
t.scheme "ned-adv360"
t.file("a.rs", "alpha\nbeta\n")
t.file("b.rs", "gamma\ndelta\n")
local ok, err = t.config [[
  local candidates = {}
  for i, text in ipairs { "a.rs:1:alpha", "a.rs:2:beta", "b.rs:2:delta" } do
    candidates[i] = { text = text, group = text:match("^[^:]+") }
  end
  ned.picker.define {
    name = "grep", prompt = "Rg: ", sort = "store",
    source = ned.source.static { name = "grep", category = "location", items = candidates },
  }
  ned.command.define("test.rg", {
    doc = "Search with the rg picker.",
    run = function() ned.picker.open("grep") end,
  })
  ned.keymap.set("global", "<f5>", "test.rg")
]]
t.ok(ok, err)

local list = "grep: a"

local function at(name)
  return t.lua(([[
    for _, v in ipairs(ned.view.list()) do
      if v.buffer.name == %q then
        local lc = v.buffer:line_col(v:selections()[1].head)
        return ("%%d:%%d"):format(lc.line, lc.col + 1)
      end
    end
  ]]):format(name))
end

local function selected()
  return t.lua [[ return ned.view.current().buffer.name ]]
end

t.open "a.rs"
t.keys "<f5>"
t.type "a"
t.keys "M-a"
t.settle()
t.eq(selected(), list, "the export shows, selected")
t.eq(t.lua [[ return ned.buffer.current().state ]], "special")

t.keys ", ,"
t.settle()
t.eq(at("a.rs"), "2:1", "the second match, in the other window")
t.eq(selected(), list, "the focus stays")
t.expect_echo("Next locus from " .. list)
t.keys ", ,"
t.settle()
t.eq(at("b.rs"), "2:1")
t.expect_echo "Past last grep hit"
t.keys ". . ."
t.settle()
t.eq(at("a.rs"), "1:1")
t.expect_echo "Moved back before first grep hit"

t.lua [[
  local v = ned.view.current()
  v:set_selections({ v.buffer:pos { line = 3 } })
]]
t.keys "<backspace>"
t.settle()
t.eq(at("a.rs"), "2:1", "the match at point")
t.eq(selected(), list)
t.expect_echo("Current locus from " .. list)
t.keys "RET"
t.settle()
t.eq(selected(), "a.rs", "RET visits it")
t.expect_echo("Current locus from " .. list)
