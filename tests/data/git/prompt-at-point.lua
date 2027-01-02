-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.prompt.layout = "list" ]]
local fixture = ...
local dir = t.git.fixture(fixture or "demo")
t.open(dir .. "/a.txt")
t.git.wait(20000)

local function git(...)
  local out = t.git.git(dir, ...)
  t.eq(out.code, 0, out.stderr)
  return (out.stdout:gsub("%s+$", ""))
end

local function wait(check, message)
  for _ = 1, 150 do
    t.git.wait(100)
    t.settle()
    if check() then return end
  end
  t.ok(false, message .. "\n" .. t.screen())
end

local function point(name, needle)
  wait(function()
    local text = t.buffer(name) or ""
    local at = text:find(needle, 1, true)
    if at and t.lua "return ned.buffer.current().name" == name then
      t.lua(("ned.view.current():set_selections({%d})"):format(at - 1))
      return true
    end
  end, name .. " should show " .. needle)
end

local function selected(value)
  wait(function()
    local current = t.lua "local s = ned.picker.session(); return s and s.current"
    return current == value and t.screen():match("%s1/%d+%s*$")
  end, "Expected selected candidate " .. value)
end

local function menu(keys, title)
  t.keys(keys)
  -- The hidden menu buffer can still contain this title while Dispatch reads Git state.
  wait(function()
    return t.lua [[ local key = ned.keymap.lookup("C-q"); return key and key.cmd == "menu.quit_all" ]]
      and (t.buffer("menu") or ""):find(title, 1, true)
  end, keys .. " opens " .. title)
end

local function command(name)
  t.keys "M-x"
  t.type(name)
  t.keys "RET"
end

return { dir = dir, git = git, point = point, selected = selected, wait = wait, menu = menu, command = command }
