-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: clip

-- Toggling normal state restores the previous state. Leaving insert state keeps a prompt open.

local t = ned.test
t.area_keys()
t.config [[
  ned.modal.initial_state { plain = "normal" }
  ned.keymap.set_many("normal", {
    t = "modal.insert", ["ESC"] = "keyboard.quit_dwim", ["SPC x"] = "modal.normal_toggle",
  })
  ned.keymap.set_many("special", {
    ["ESC"] = "keyboard.quit_dwim", ["SPC x"] = "modal.normal_toggle",
  })
  ned.keymap.set_many("insert", { ["C-c x"] = "modal.normal_toggle" })
]]

local function state()
  return t.ext("clip", "state")
end

t.type "abcdef"
t.lua [[ ned.modal.enter("normal") ]]

local function current()
  return t.lua "return ned.modal.current()"
end

t.keys "SPC x"
t.expect_echo "Already in normal state"
t.eq(current(), "normal")

t.lua [[ ned.modal.enter("special") ]]
t.keys "SPC x"
t.eq(current(), "normal")
t.keys "t ESC"
t.eq(current(), "normal")
t.keys "SPC x"
t.eq(current(), "special", "back to the state the toggle left")

t.lua [[ ned.modal.enter("insert") ]]
t.keys "C-c x"
t.eq(current(), "normal")
t.keys "SPC x"
t.eq(current(), "insert")
t.keys "ESC"
t.eq(current(), "normal")

t.keys "M-x"
t.ok(t.screen():find("Run command", 1, true), "the prompt is open")
t.eq(t.lua "return ned.modal.current()", "insert", "a prompt starts in insert state")
t.keys "ESC"
t.eq(t.lua "return ned.modal.current()", "normal")
t.ok(t.screen():find("Run command", 1, true), "the prompt stays open")
t.keys "SPC x"
t.eq(current(), "insert", "with nothing remembered, the toggle gives the prompt's own insert state")
t.keys "ESC"
t.eq(current(), "normal")
t.keys "ESC"
t.ok(not t.screen():find("Run command", 1, true), "the second ESC closed it")

t.lua [[ ned.modal.enter("modeless") ]]
t.keys "C-a C-d"
t.expect_text("scratch", "bcdef")
t.keys "C-u 2 C-d"
t.expect_text("scratch", "def")
t.eq(state().ring[1], "bc", "a counted deletion is a kill")
t.keys "C-e C-u 5 C-d"
t.expect_echo "End of buffer"
t.expect_text("scratch", "def")

t.lua [[
  ned.buffer.current():set_mode("page")
  browse = ned.modal.state { name = "browse", map = { ["SPC x"] = "modal.normal_toggle" } }
  ned.modal.enter("browse")
]]
t.keys "SPC x"
t.eq(current(), "normal")
t.lua "browse:remove()"
t.keys "SPC x"
t.expect_echo "No browse state any more: special state instead"
t.eq(current(), "special")
