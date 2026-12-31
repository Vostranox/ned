-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Searching a menu preserves its keymap and selection through redraws and cancellation.

local t = ned.test
t.area_keys()
local ok, err = t.config [[
  ned.menu.define {
    name = "test.menu",
    title = "Test",
    value = { "--verbose" },
    switches = { { "-a", "--all", "Every file" }, { "-v", "--verbose", "Say more" } },
    groups = {
      { title = "Run", { "c", "Collect écho", id = "collect", run = function(args) collected = table.concat(args, " ") end } },
      { title = "Other", { "o", "Other", id = "other", run = function() other = true end } },
    },
  }
  ned.command.define("test.menu", {
    doc = "Open the test menu.",
    run = function() ned.menu.open("test.menu") end,
  })
  ned.keymap.set("global", "<f5>", "test.menu")
]]
t.ok(ok, err)

t.keys "<f5>"
t.ok(t.screen():find("Arguments\n", 1, true), "the menu shows")
t.ok(t.screen():find("%-a  ○ Every file +%-%-all"), "with its switch: " .. t.screen())
t.ok(t.screen():find("Test\n\nArguments", 1, true), "the card's title row names the menu")
t.eq(t.lua "return table.concat(ned.menu.args(), ' ')", "--verbose", "its arguments start from its value")
t.eq(t.lua "return #ned.view.list()", 2, "in a card over the window")
t.keys "- a"
t.eq(t.lua "return table.concat(ned.menu.args(), ' ')", "--all --verbose", "the switch toggled")
t.keys "c"
t.eq(t.lua "return collected", "--all --verbose", "the suffix ran with the menu's arguments")
t.eq(t.lua "return #ned.view.list()", 1, "the suffix closed the menu")
t.type "x"
t.expect_text("scratch", "x")

t.keys "<f5>"
t.eq(t.lua "return #ned.view.list()", 2)
t.type "y"
t.eq(t.lua "return #ned.view.list()", 2, "an unused letter stays in the menu")
t.expect_text("scratch", "x")
t.keys "C-g"
t.type "y"
t.expect_text("scratch", "xy")

t.keys "<f5>"
t.keys "C-s"
t.type "coll"
t.eq(t.lua "return #ned.view.list()", 2, "the search keeps the menu open")
t.ok(t.echo():find("^coll  Search"), t.echo())
t.lua "collected = nil"
t.keys "RET"
t.eq(t.lua "return collected", "--verbose", "RET ran the item at the match")
t.eq(t.lua "return #ned.view.list()", 1, "which closed the menu")
t.expect_text("scratch", "xy")

t.lua "collected = nil"
t.keys "<f5> C-s"
t.eq(t.lua [[ return ned.keymap.lookup("é").cmd ]], "isearch.printing_char")
t.type "écho"
t.ok(t.echo():find("^écho  Search"), t.echo())
t.eq(t.lua "return collected", nil, "the query's c stayed in the search")
t.keys "RET"
t.eq(t.lua "return collected", "--verbose")
t.expect_text("scratch", "xy")

t.keys "<f5>"
t.keys "C-s"
t.type "other"
t.keys "C-g"
t.eq(t.lua "return #ned.view.list()", 2, "C-g ends the search, the menu stays")
t.keys "C-g"
t.eq(t.lua "return #ned.view.list()", 1, "a second C-g closes it")

t.keys "<f5>"
t.keys "C-s"
t.type "coll"
t.keys "ESC"
t.eq(t.lua "return #ned.view.list()", 2, "Esc ends the search, the menu stays")
t.ok(not t.echo():find("Search"), "the search ended: " .. t.echo())
t.lua "collected = nil"
t.keys "RET"
t.eq(t.lua "return collected", "--verbose", "RET ran the item at the match")
t.eq(t.lua "return #ned.view.list()", 1, "which closed the menu")

t.keys "<f5>"
t.keys "C-s"
t.type "coll"
t.keys "ESC ESC"
t.eq(t.lua "return #ned.view.list()", 1, "a second Esc closes the menu")
t.expect_text("scratch", "xy")

t.keys "<f5>"
t.keys "C-s"
t.type "collzz"
t.keys "RET"
t.eq(t.lua "return #ned.view.list()", 2, "a failed search cannot run the last match")
t.ok(t.echo():find("^collzz  Failing"), t.echo())
t.keys "C-g"
t.ok(t.echo():find("^coll  Search"), "the failing part dropped: " .. t.echo())
t.eq(t.lua "return #ned.view.list()", 2)
t.keys "C-g"
t.ok(not t.echo():find("Search"), "the search ended: " .. t.echo())
t.eq(t.lua "return #ned.view.list()", 2, "the menu stays")
t.keys "C-g"
t.eq(t.lua "return #ned.view.list()", 1, "the next C-g closes it")
t.expect_text("scratch", "xy")

t.keys "<f5>"
t.keys "C-n C-n C-n C-n C-n C-p"
t.keys "RET"
t.eq(t.lua "return other", true, "the last item ran: " .. (t.buffer("menu") or ""))
t.eq(t.lua "return #ned.view.list()", 1)

local function args()
  return t.lua "return table.concat(ned.menu.args(), ' ')"
end
t.keys "<f5>"
t.keys "C-n RET"
t.eq(args(), "--all --verbose", "RET toggled the switch at point")
t.keys "RET"
t.eq(args(), "--verbose", "point stayed on it: RET toggled it back")
t.keys "C-n RET"
t.eq(args(), "", "C-n went on from it to the next switch")
t.keys "C-g"
t.eq(t.lua "return #ned.view.list()", 1)

t.keys "<f5>"
t.keys "q"
t.eq(t.lua "return #ned.view.list()", 1, "q closes the menu")
t.expect_text("scratch", "xy")

ok, err = t.config [[
  count = 0
  ned.command.define("test.count", {
    doc = "Count calls.",
    run = function() count = count + 1 end,
  })
  ned.menu.define {
    name = "test.plain",
    title = "Plain",
    groups = { {
      { "c", "Count", command = "test.count" },
      { ", k", "Count without a region", id = "without-region", command = "test.count", when = "region.inactive" },
    } },
  }
  ned.keymap.global(", k", "test.count")
  ned.keymap.global(", z", "test.count")
]]
t.ok(ok, err)
t.lua [[
  ned.view.current():set_selections({{head = 1, mark = 0}}, {region = "active"})
  ned.menu.open("test.plain")
]]
t.keys ", k"
t.eq(t.lua("return count"), 0, "a hidden suffix blocks the same sequence in the global map")
t.keys ", z"
t.eq(t.lua("return count"), 0, "an unused suffix also stays in the menu")
t.keys "c"
t.eq(t.lua("return count"), 1)
t.lua [[ ned.spawn(function() ned.command.run("command.repeat") end) ]]
t.settle()
t.eq(t.lua("return count"), 2, "repeat runs the plain suffix after the card closed")
