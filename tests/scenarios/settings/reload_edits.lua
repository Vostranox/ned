-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Compatible edits survive and run their new appliers on reload.
local t = ned.test
t.scheme "emacs"
local config = t.lua "return ned.dirs.config"
local ok, err = t.config [[
  ned.option.define { name = "user.flag", type = ned.t.bool, default = false, doc = "A flag." }
  ned.option.define { name = "user.count", type = ned.t.int, default = 1, doc = "A count." }
  ned.option.define { name = "user.other", type = ned.t.bool, default = false, doc = "Another flag." }
  ned.option.define { name = "user.gone", type = ned.t.bool, default = false, doc = "An old flag." }
  ned.option.define { name = "user.refused", type = ned.t.bool, default = false, doc = "A switch." }
]]
t.ok(ok, err)
t.keys "M-x settings.change RET user.count RET C-a C-k 12 RET"
t.settle()
t.eq(t.lua "return ned.opt.user.count", 12)
for _, name in ipairs { "flag", "other", "gone", "refused" } do
  t.keys("M-x settings.change RET user." .. name .. " RET true RET")
  t.settle()
end
t.file(config .. "/init.lua", "broken =")
t.keys "M-x settings.reload RET"
t.settle()
t.expect_echo_match "Reloading the configuration failed"
t.file(config .. "/init.lua", [[
  ned.option.define {
    name = "user.flag", type = ned.t.bool, default = false, doc = "A flag.",
    apply = function(new) applied = new end,
  }
  ned.option.define { name = "user.other", type = ned.t.int, default = 2, doc = "A number." }
  ned.option.define { name = "user.count", type = ned.t.number, default = 1, doc = "A count." }
  ned.option.define {
    name = "user.refused", type = ned.t.bool, default = false, doc = "A switch.",
    apply = function(new) if new then error("cannot switch on") end end,
  }
]])
t.keys "M-x settings.reload RET"
t.settle()
t.eq(t.lua "return ned.opt.user.flag", true)
t.eq(t.lua "return applied", true)
t.eq(t.lua "return ned.opt.user.other", 2)
t.eq(t.lua "return ned.opt.user.count", 12, "a number accepts the pending integer")
t.eq(t.lua "return ned.opt.user.refused", false)
t.keys "M-x settings.menu RET"
t.ok(t.buffer("menu"):find("save (2 unsaved *)", 1, true), t.buffer("menu"))
t.keys "S y"
t.settle()
t.expect_echo_match "^Saved 2 settings to .*settings%.toml$"
local f = assert(io.open(config .. "/settings.toml", "r"))
local saved = f:read("a")
f:close()
t.ok(saved:find("flag = true", 1, true), saved)
t.ok(saved:find("count = 12.0", 1, true), saved)
t.keys "S"
t.expect_echo "No unsaved settings"
t.keys "C-g"
t.file(config .. "/local.lua", [[
  ned.option.define { name = "user.gone", type = ned.t.bool, default = false, doc = "A new flag." }
]])
t.keys "M-x settings.reload RET"
t.settle()
t.eq(t.lua "return ned.opt.user.gone", false, "a different owner cannot inherit the old edit")
t.eq(t.lua "return ned.opt.user.flag", true, "the new definition sees the saved edit")
t.eq(t.lua "return ned.opt.user.count", 12)
t.keys "M-x settings.change RET user.flag RET false RET"
t.settle()
t.keys "M-x settings.save RET y"
t.settle()
t.keys "M-x settings.reload RET"
t.settle()
t.eq(t.lua "return ned.opt.user.flag", false, "reset removed the saved edit")
