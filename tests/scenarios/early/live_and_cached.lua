-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Font and theme changes apply immediately and are cached for the next startup.
-- ext: api

local t = ned.test
t.area_keys()
local ok, err = t.config [[
  ned.theme.define("dusk", { inherits = "gruber-material-dark-intense", palette = { bg = "#202840" } })
  ned.opt.frame.backdrop = "glass"
  ned.opt.frame.blur = 24.5
  ned.opt.font.size = 16
  ned.opt.ui.theme = "dusk"
]]
t.ok(ok, err)
t.eq(t.lua "return ned.opt.font.size", 16, "init.lua's size")
t.eq(t.lua "return ned.theme.current()", "dusk", "init.lua's theme, bound at once")
local messages = t.buffer "Messages" or ""
t.ok(not messages:find("[warning]", 1, true), "no warning:\n" .. messages)
t.ok(not messages:find("next start", 1, true), "nothing waits for a restart:\n" .. messages)

t.lua [[ ned.option.set("font.size", 11, { frame = ned.frame.current() }) ]]
t.ext("api", "startup_idle")
t.settle()

local function read(path)
  local f = io.open(path, "rb")
  if f == nil then
    return nil
  end
  local text = f:read("a")
  f:close()
  return text
end
local state = t.lua "return ned.dirs.state"
local cache = read(state .. "/early.json")
t.ok(cache ~= nil, "early.json is written once the start is idle")
t.ok(cache:find('"format": "ned-early"', 1, true), cache)
local size = cache:match '"font%.size": (%b{})'
t.ok(size, "the size init.lua set is kept: " .. cache)
t.ok(size:find('"value": 16', 1, true), "the global value, not the frame's 11: " .. size)
t.ok(size:find('"settings": 10.5', 1, true), "beside what settings.toml gave (the default): " .. size)
local backdrop = cache:match '"frame%.backdrop": (%b{})'
local blur = cache:match '"frame%.blur": (%b{})'
t.ok(backdrop and backdrop:find('"value": "glass"', 1, true), cache)
t.ok(blur and blur:find('"value": 24.5', 1, true), cache)
local theme = cache:match '"ui%.theme": (%b{})'
t.ok(theme and theme:find('"value": "dusk"', 1, true), "the theme: " .. cache)
t.ok(cache:find('"background": "#202840"', 1, true), "the theme's background, which the first window clears to: " .. cache)
t.ok(not cache:find('"frame.opacity"', 1, true), "what the startup files left alone is not kept: " .. cache)
