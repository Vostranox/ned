-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Paging delayed key hints preserves prefix bindings and respects changes to the interrupt key.

local t = ned.test
t.area_keys()
t.file(t.lua "return ned.dirs.config" .. "/keys/hints.lua", [[
local leader = { ["h s"] = "file.save" }
for c in ("abcdefgijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"):gmatch "." do
  leader[c] = "move.left"
end
return {
  inherits = "area-keys",
  initial_states = { plain = "normal", text = "normal" },
  options = { ["keys.key_hints"] = false },
  maps = { leader = leader, global = { ["C-x C-h"] = "select.buffer" } },
}
]])
t.scheme "hints"

local function listing()
  return t.screen():find("→") ~= nil
end

local function card()
  return t.buffer("key-hints") or ""
end
local function card_has(pattern)
  t.ok(card():find(pattern), pattern .. ": " .. card())
end

t.eq(t.lua [[ return ned.option.get("keys.key_hints") ]], false, "off at first")
t.keys "C-x"
t.settle()
t.ok(not listing(), "off: no list")
t.keys "C-g"

t.keys "M-x"
t.type "keys.key_hints_toggle"
t.keys "RET"
t.eq(t.lua [[ return ned.option.get("keys.key_hints") ]], true, "the toggle turns it on")
-- Settling would run the clock past the hint delay.
t.lua [[
  shown_at = {}
  local function shows()
    for _, v in ipairs(ned.view.list()) do
      if v.role == "float" and v.buffer and v.buffer.name == "key-hints" then return true end
    end
    return false
  end
  for _, ms in ipairs { 900, 1100 } do
    ned.timer.after(ms, function() shown_at[ms] = shows() end)
  end
]]
t.keys "C-x"
t.settle()
t.eq(t.lua "return shown_at[900]", false, "nothing before the delay")
t.eq(t.lua "return shown_at[1100]", true, "the card after it")
card_has "^C%-x%- %[1 of %d+%]\n"
card_has "%( → macro%.start"
card_has "2 → window%.split_below"
t.ok(not card():find("C-h: pages", 1, true), "the test binds C-x C-h, so C-x does not page on C-h")
t.keys "C-g"
t.ok(not listing(), "C-g clears the list")
t.expect_echo "Cancelled"
t.eq(t.lua "return ned.frame.current().echo_rows", 1, "and Cancelled takes one row, not the list's height")

t.file("notes.txt", "notes\n")
t.open "notes.txt"
t.lua [[ ned.opt.keys.interrupt_keys = { "<f7>", "<f8>" } ]]
t.keys "SPC"
t.settle()
card_has "^SPC%- %[1 of %d+%] C%-h: pages"
t.keys "C-h"
card_has "n: next page"
card_has "<f7>: quit"
t.keys "n"
card_has "^SPC%- %[2 of %d+%]"
t.keys "h"
t.settle()
card_has "^SPC h%-"
t.keys "<f8>"
t.ok(not listing(), "the other interrupt key also closes the hints")
t.lua [[ ned.option.reset("keys.interrupt_keys") ]]

for _, option in ipairs { "keys.key_hints_page_key", "keys.key_hints_next_key", "keys.key_hints_previous_key" } do
  t.lua(("ned.option.set(%q, 'C-g')"):format(option))
  t.keys "SPC"
  t.settle()
  card_has "^SPC%- %[1 of %d+%]\n"
  t.ok(not card():find("pages", 1, true), option .. ": " .. card())
  t.keys "C-g"
  t.ok(not listing(), option .. ": C-g closes the hints")
  t.expect_echo "Cancelled"
  t.lua(("ned.option.reset(%q)"):format(option))
end

t.lua [[ ned.opt.keys.key_hints_next_key = "<f9>" ]]
t.keys "SPC"
t.settle()
t.keys "C-h"
card_has "<f9>: next page"
t.lua [[ ned.opt.keys.interrupt_keys = { "C-g", "<f9>" } ]]
t.keys "<f9>"
t.ok(not listing(), "<f9> now interrupts instead of turning the page")
t.expect_echo "Cancelled"
t.lua [[
  ned.option.reset("keys.interrupt_keys")
  ned.option.reset("keys.key_hints_next_key")
]]

t.lua [[ ned.opt.keys.key_hints_next_key = "<f9>" ]]
t.keys "SPC"
t.settle()
t.keys "C-h"
card_has "<f9>: next page"
t.lua [[
  ned.opt.keys.interrupt_keys = { "C-g", "<f9>" }
  ned.input.feed("<f9>")
]]
t.settle()
t.ok(not listing(), "<f9> interrupts although the card still showed it as a paging key")
t.expect_echo "Cancelled"
t.lua [[
  ned.option.reset("keys.interrupt_keys")
  ned.option.reset("keys.key_hints_next_key")
]]

t.lua [[
  probe = nil
  ned.command.define("probe.lower", { doc = "The global map's key.", run = function() probe = "lower" end })
  ned.command.define("probe.upper", { doc = "The layer's key.", run = function() probe = "upper" end })
  for c in ("abcdefghijklmnopqrstuvwxyABCDEFGHIJKLMNOPQRSTUVWXY0123456789"):gmatch "." do
    ned.keymap.set("global", "C-c q " .. c, "probe.lower")
  end
  ned.keymap.set("global", "C-c q z a", "probe.lower")
  ned.keymap.layer { name = "probe.layer", priority = 500, map = "probe.layer" }
  ned.keymap.set("probe.layer", "C-c q z b", "probe.upper")
]]
for _, case in ipairs { { "a", "lower" }, { "b", "upper" } } do
  t.lua "probe = nil"
  t.keys "C-c q"
  t.settle()
  card_has "^C%-c q%- %[1 of %d+%] C%-h: pages"
  t.keys "C-h"
  t.keys "n"
  t.keys("z " .. case[1])
  t.settle()
  t.eq(t.lua "return probe", case[2], "C-c q z " .. case[1] .. " after a page turn")
end

t.lua [[
  probe = nil
  ned.keymap.set("global", "C-c q z C-h", "probe.upper")
]]
t.keys "C-c q"
t.settle()
card_has "^C%-c q%- %[1 of %d+%] C%-h: pages"
t.lua [[ ned.input.feed("z C-h") ]]
t.settle()
t.eq(t.lua "return probe", "upper", "C-h after the further prefix z")
t.lua "probe = nil"
t.keys "C-c q"
t.settle()
card_has "^C%-c q%- %[1 of %d+%] C%-h: pages"
t.lua [[
  ned.keymap.set("global", "C-c q C-h x", "probe.upper")
  ned.input.feed("C-h x")
]]
t.settle()
t.eq(t.lua "return probe", "upper", "C-h after a binding added for it")

t.lua [[
  ned.keymap.set_many("normal", {
    ["<f9> b"] = ned.keymap.define("user.buffers", { doc = "Buffers. Switch or close a buffer." }),
    ["<f9> t"] = ned.keymap.define("user.tools"),
    ["<f9> p s"] = "file.save",
    ["<f9> w"] = ned.keymap.define("user.wide", { doc = ("界"):rep(14) }),
  })
]]
t.keys "<f9>"
t.settle()
t.eq(card():match("b → (%S+)"), "+Buffers", card())
card_has "t → %+user%.tools"
card_has "p → %+prefix"
t.eq(card():match("w → (%S+)"), "+" .. ("界"):rep(12) .. "…", card())
t.lua [[ ned.keymap.define("user.tools", { doc = "More tools." }) ]]
t.settle()
card_has "t → %+More tools"
t.keys "C-g"

t.lua [[ ned.keys.set("normal", "<f8> i", "probe.upper") ]]
t.keys "<f8>"
t.settle()
card_has "i → probe%.upper"
t.lua [[ ned.keys.set("normal", "<f8> i", false)
         ned.keys.set("normal", "<f8> x", "probe.lower") ]]
t.settle()
card_has "x → probe%.lower"
t.ok(not card():find("probe.upper", 1, true), card())
t.lua [[ ned.keymap.set("probe.transient", "<f8> x", "probe.upper")
         overlay = ned.keymap.transient { map = "probe.transient", keep = true } ]]
t.settle()
card_has "x → probe%.upper"
t.lua [[ overlay:pop() ]]
t.settle()
card_has "x → probe%.lower"
t.lua [[
  ned.keymap.set("probe.span", "<f8> s", "probe.upper")
  ned.buffer.current():set_span(0, 1, { keymap = "probe.span" })
  ned.view.current():set_selections({ { head = 0 } })
]]
t.settle()
card_has "s → probe%.upper"
t.lua [[
  inside = ned.view.current()
  outside = inside:split("below")
  outside:set_selections({ { head = 3 } })
  outside:select()
]]
t.settle()
t.ok(not card():find("s → probe.upper", 1, true), card())
t.lua [[ inside:select() ]]
t.settle()
card_has "s → probe%.upper"
t.lua [[ inside:set_selections({ { head = 3 } }) ]]
t.settle()
t.lua [[ ned.modal.enter("insert") ]]
t.settle()
t.eq(card(), "", "no continuations in insert state")
t.lua [[ ned.modal.enter("normal") ]]
t.settle()
card_has "x → probe%.lower"
t.keys "x"
t.eq(t.lua "return probe", "lower")
t.ok(not listing(), "the command dismissed its card")

t.lua [[ ned.option.set("keys.key_hints", false) ]]
t.keys "C-x"
t.settle()
t.ok(not listing(), "off again")
t.keys "C-g"
