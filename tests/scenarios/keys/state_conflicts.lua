-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Modal state bindings take precedence over section keys. Help identifies the hidden binding.

local t = ned.test
t.file(t.lua "return ned.dirs.config" .. "/keys/scroll.lua", [[
return {
  areas = require "ned.keys.areas",
  initial_states = { plain = "normal" },
  maps = { special = {
    ["("] = "view.half_page_down",
  } },
}
]])
t.scheme "scroll"
local ok, err = t.config [[
  inside = 0
  ned.list.define("folds", {})
  ned.keymap.define("folds", { parents = { "list", "foldable-sections" } })
  ned.command.define("test.inside", {
    doc = "Counts a key the section's own keymap answered.",
    run = function() inside = inside + 1 end,
  })
  ned.keymap.set("test-fruit", "<f7>", "test.inside")
  ned.keymap.set("test-fruit", "(", "test.inside")
  local list = ned.list.create { name = "folds", mode = "folds" }
  ned.section.render(list, function(w)
    w:section("group", "fruit", function(w)
      w:heading("Fruit")
      w:item("apple", { kind = "entry", data = "apple" })
    end, { keymap = "test-fruit" })
    w:item("Outside", { kind = "entry", data = "outside" })
  end)
  ned.list.show(list, "here")
]]
t.ok(ok, err)
t.expect_text("folds", "Fruit\napple\nOutside\n")
t.eq(t.lua "return ned.modal.current()", "special", "a list starts in the special state")
t.lua [[ ned.view.current():set_selections({ 7 }) ]]
t.settle()

t.keys "<f7>"
t.settle()
t.eq(t.lua "return inside", 1, "the section's key the state leaves free")
t.keys "("
t.settle()
t.eq(t.lua "return inside", 1, "the state's `(` scrolls, also on the section")

local function messages()
  return t.buffer "Messages"
end
local said = "[ned][warning] special ( (view.half_page_down) shadows test.inside in test-fruit"
t.ok(messages():find(said, 1, true), "reported once the section showed:\n" .. messages())
local _, count = messages():gsub("shadows test.inside in test%-fruit", "")
t.eq(count, 1, "once")

t.lua [[ ned.view.current():set_selections({ 7 }) ]]
t.keys "<f1> c ("
t.settle()
t.ok(
  t.echo():find("( runs the command view.half_page_down (found in special", 1, true)
    and t.echo():find("; here it shadows test.inside (test-fruit)", 1, true),
  "describe-key briefly: " .. t.echo()
)

t.keys "M-x keys.conflicts RET"
t.settle()
local list = t.buffer "Key Conflicts"
local row = list:find("(  view.half_page_down  shadows test.inside in test-fruit", 1, true)
t.ok(row, "listed:\n" .. list)

t.lua(string.format("ned.view.current():set_selections({ %d })", row - 1))
t.keys "RET"
t.settle()
t.eq(t.lua [[ return ned.buffer.current().name ]], "scroll.lua", "the scheme's file")
local line = t.lua [[
  local b = ned.buffer.current()
  local n = b:line_col(ned.window.current():selections()[1].head).line
  local i = 0
  for l in (b:text() .. "\n"):gmatch("([^\n]*)\n") do
    i = i + 1
    if i == n then return l end
  end
]]
t.ok(line:find("half_page_down", 1, true), "at the row of `(`: " .. line)

t.config [[ ned.keys.set("special", "<f7>", "move.down") ]]
t.settle()
t.ok(
  messages():find("[ned][warning] special <f7> (move.down) shadows test.inside in test-fruit", 1, true),
  "a new conflict from Lua:\n" .. messages()
)
