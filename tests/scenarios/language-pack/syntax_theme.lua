-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A theme override for a specific syntax capture leaves related captures unchanged.

local t = ned.test
t.area_keys()

t.open(t.file("a.rs", "use std::fmt;\nfn main() {}\n"))
t.settle()
local function face_at(text)
  return t.lua(([[
    local b = ned.buffer.current()
    local at = b:text(0, b:len()):find(%q, 1, true) - 1
    for _, h in ipairs(ned.syntax.highlights(nil, at, at + 1)) do
      if h.start <= at and at < h["end"] then return h.face end
    end
  ]]):format(text))
end
t.eq(face_at("use"), "syntax-keyword", "the default theme names no capture")

t.lua [[
  ned.theme.define("captures", {
    kind = "dark",
    inherits = "gruber-material-dark-intense",
    faces = { ["keyword.control.import"] = { fg = "#ff0000" } },
  })
]]
t.lua [[ ned.opt.ui.theme = "captures" ]]
t.settle()
t.eq(face_at("use"), "keyword.control.import", "the theme's capture face")
t.eq(face_at("fn"), "syntax-keyword", "keyword.function falls back on the keyword face")
t.eq(face_at("main"), "syntax-function-name")

t.lua [[ ned.opt.ui.theme = "gruber-material-dark-intense" ]]
t.settle()
t.eq(face_at("use"), "syntax-keyword", "a theme switched away leaves its capture names")
