-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Lua lists dispatch navigation and actions according to the item at point.

local t = ned.test
t.area_keys()
t.config [[
  heard, ups, renders = {}, 0, 0
  ned.list.define("things", {
    visit = function(buf, item, how)
      ned.sleep(0)
      heard[#heard + 1] = how .. " " .. item.data
    end,
    up = function(buf) ups = ups + 1 end,
    refine = function(buf, item) heard[#heard + 1] = "refine " .. item.data end,
    skip = { "prompt" },
  })
  local list = ned.list.create { name = "things", mode = "things" }
  ned.section.render(list, function(w)
    renders = renders + 1
    w:line("Things", "bold")
    w:section("group", "fruit", function(w)
      w:heading("Fruit")
      w:item("alpha", { kind = "entry", data = "alpha" })
      w:item("beta", { kind = "entry", data = "beta" })
      w:item("> prompt", { kind = "prompt", data = "prompt" })
      w:item("gamma", { kind = "entry", data = "gamma" })
    end)
  end)
  ned.list.show(list, "here")
]]

local function last()
  return t.lua "return heard[#heard]"
end

t.eq(t.lua "return ned.buffer.current().name", "things")
t.expect_text("things", "Things\nFruit\nalpha\nbeta\n> prompt\ngamma\n")
t.eq(t.lua "return ned.list.items(ned.buffer.current()):count()", 5, "the section and its four items")

t.keys "+ , i"
t.settle()
t.eq(last(), "here alpha", "`+` goes to the first item, the section; `,` to alpha")
t.keys ", , i"
t.settle()
t.eq(last(), "here gamma", "the prompt is skipped")
t.keys ". i"
t.settle()
t.eq(last(), "here beta")
t.keys "RET"
t.settle()
t.eq(last(), "other beta")
t.keys "<backspace>"
t.settle()
t.eq(last(), "preview beta")
t.keys "- i"
t.settle()
t.eq(last(), "here gamma", "`-` goes to the last item")
t.keys ","
t.expect_echo "Moved past last item"

t.keys "h"
t.settle()
t.eq(t.lua "return ups", 1)
t.keys "/"
t.settle()
t.eq(last(), "refine gamma")

t.eq(t.lua "return renders", 1)
t.keys "g"
t.settle()
t.eq(t.lua "return renders", 2, "`g` renders the list again")
t.expect_text("things", "Things\nFruit\nalpha\nbeta\n> prompt\ngamma\n")
