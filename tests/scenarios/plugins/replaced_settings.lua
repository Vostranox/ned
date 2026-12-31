-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local t = ned.test
t.scheme "emacs"
local config = t.lua "return ned.dirs.config"
local function load_package(dir, main)
  dir = config .. "/pkgs/" .. dir
  t.file(dir .. "/lua/" .. main .. ".lua", [[
    ned.option.define {
      name = "user.label", type = ned.t.string, default = "new", doc = "A label.",
      apply = function(value) applied = value end,
    }
    return {}
  ]])
  t.file(config .. "/init.lua", ([[
    applied = nil
    ned.pkg.add { "labels", dir = %q, main = %q }
  ]]):format(dir, main))
  t.keys "M-x settings.reload RET"
  t.settle()
  t.eq(t.lua [[return ned.pkg.get("labels").state]], "loaded")
end

load_package("one", "labels")
for _, source in ipairs { { "two", "labels" }, { "two", "alternate" } } do
  t.keys "M-x settings.change RET user.label RET <home> C-k old RET"
  t.settle()
  t.eq(t.lua "return applied", "old")
  load_package(source[1], source[2])
  t.eq(t.lua "return ned.opt.user.label", "new")
  t.eq(t.lua "return applied", nil, "the replacement never applied the other package's edit")
  t.keys "M-x settings.save RET"
  t.expect_echo "No unsaved settings"
end
