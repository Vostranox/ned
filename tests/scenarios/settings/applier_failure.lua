-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A failed settings toggle restores the old value and reports the applier's error.

local t = ned.test
t.scheme "ned-adv360"

local function settings_menu(keys)
  t.keys "M-x"
  t.type "settings.menu"
  t.keys "RET"
  if keys then
    t.keys(keys)
  end
end
t.config [[
  ned.option.define {
    name = "test.subwords", type = ned.t.bool, default = false,
    doc = "Whether word motions stop inside camelCase words.",
    apply = function(new)
      if new then error("subwords cannot start") end
    end,
  }
  ned.menu.settings {
    name = "settings",
    title = "Settings",
    columns = { { title = "Test", { "k", "subwords", option = "test.subwords" } } },
  }
]]

settings_menu()
t.ok(t.screen():find("k  subwords off", 1, true), t.screen())
t.keys "k"
t.eq(t.lua "return ned.option.get('test.subwords')", false, "the failed applier restored the value")
t.expect_echo_match "subwords cannot start"
t.ok(t.screen():find("k  subwords off", 1, true), "the menu shows the restored value")
t.ok(not t.screen():find("subwords off *", 1, true), "nothing to save")
t.keys "C-g"
t.ok(not t.screen():find("subwords", 1, true), "C-g closes the menu")
