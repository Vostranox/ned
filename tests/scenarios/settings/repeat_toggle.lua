-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
local text = "first\nsecond\nlast\n"
for _, scheme in ipairs { "emacs", "ned-adv360" } do
  t.scheme(scheme)
  t.resize(112, 22)
  t.open(t.file(scheme .. ".txt", text))
  t.lua "ned.opt.frame.decorations = true"
  t.keys "M-x settings.menu RET"
  t.ok(t.screen():find("w  decorations on", 1, true), t.screen())
  t.keys "w"
  t.settle()
  t.eq(t.lua "return ned.opt.frame.decorations", false)
  t.keys "w"
  t.settle()
  t.eq(t.buffer(scheme .. ".txt"), text)
  t.eq(t.lua "return ned.opt.frame.decorations", true)
  t.keys "C-g"

  -- Show all columns so the first item is lsp.enable.
  t.resize(240, 60)
  local before = t.lua "return ned.opt.lsp.enable"
  t.keys "M-x settings.menu RET C-n x RET"
  t.eq(t.lua "return ned.opt.lsp.enable", not before, "Return toggled the selected item after an unused letter")
  t.eq(t.buffer(scheme .. ".txt"), text)
  t.keys "C-n RET"
  t.eq(t.lua "return ned.opt.lsp.enable", before)
  t.keys "C-g"
end
