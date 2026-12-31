-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A transient keymap can stay active for its own keys and release the next unrelated key.

local t = ned.test
t.area_keys()
local ok, err = t.config [[
  exits = 0
  ned.command.define("user.next", { doc = "Insert n.", run = function(cx) cx.buffer:insert("n") end })
  ned.command.define("user.check_exit", {
    doc = "Record the menu state.",
    run = function() active_on_entry, exits_on_entry = menu.active, exits end,
  })
  ned.command.define("user.menu", {
    doc = "Open the menu.",
    run = function()
      menu = ned.keymap.transient {
        map = "user-menu",
        keep = "in_map",
        echo = "n: next",
        on_exit = function() exits = exits + 1 end,
      }
    end,
  })
  ned.command.define("user.timed", {
    doc = "Open the menu for half a second of idle time.",
    run = function()
      timed = ned.keymap.transient { map = "user-menu", keep = "in_map", timeout_ms = 500 }
    end,
  })
  ned.keymap.set("user-menu", "n", "user.next")
  ned.keymap.set("global", "<f5>", "user.menu")
  ned.keymap.set("global", "<f6>", "user.timed")
]]
t.ok(ok, err)

t.keys "<f5>"
t.expect_echo "n: next"
t.keys "n n"
t.expect_text("scratch", "nn")
t.eq(t.lua "return menu.active", true)
t.type "x"
t.expect_text("scratch", "nnx")
t.eq(t.lua "return menu.active", false)
t.eq(t.lua "return exits", 1)
t.lua "menu:pop()"
t.eq(t.lua "return exits", 1, "a transient exits once")

t.keys "<f6>"
t.advance(300)
t.keys "n"
t.advance(300)
t.eq(t.lua "return timed.active", true, "300 ms idle since the key")
t.advance(300)
t.eq(t.lua "return timed.active", false)
t.expect_text("scratch", "nnxn")

t.lua [[kept = ned.keymap.transient { map = "user-menu", keep = true }]]
t.keys "n"
t.eq(t.lua "return kept.active", true, "keep = true is Emacs' KEEP-PRED t")
t.type "y"
t.eq(t.lua "return kept.active", false)
t.expect_text("scratch", "nnxnny")

for _, ms in ipairs({ "1e300", "-1", "0/0", "math.huge" }) do
  t.eq(
    t.lua("return (pcall(ned.keymap.transient, { map = 'user-menu', timeout_ms = " .. ms .. " }))"),
    false,
    ms .. " ms is refused"
  )
end
t.lua [[far = ned.keymap.transient { map = "user-menu", keep = "in_map", timeout_ms = 1e22 }]]
t.advance(1000)
t.eq(t.lua "return far.active", true, "a timeout past the clock never comes")
t.lua "far:pop()"

t.keys "<f5> M-x user.next RET"
t.settle()
t.eq(t.lua "return menu.active", true, "choosing the menu's own command keeps it active")
t.keys "M-x user.check_exit RET"
t.settle()
t.eq(t.lua "return active_on_entry", false, "the unrelated command sees the menu closed")
t.eq(t.lua "return exits_on_entry", 2, "on_exit ran before the command")

