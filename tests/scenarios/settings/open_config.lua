-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Opening init.lua creates a template only when missing, as in crux-find-user-init-file.

local t = ned.test
t.scheme "ned-adv360"
-- At 24 rows the card hides the Config column.
t.resize(80, 30)

local function read(name)
  t.lua(([[
    ned.spawn(function()
      local ok, text = pcall(ned.fs.read, ned.dirs.config .. "/%s")
      read_back = ok and text or nil
    end)
  ]]):format(name))
  t.settle()
  return t.lua "return read_back"
end

local function write(name, text)
  t.lua(([[ ned.spawn(function() ned.fs.write(ned.dirs.config .. "/%s", %q) end) ]]):format(name, text))
  t.settle()
end

local function run(command)
  t.keys "M-x"
  t.type(command)
  t.keys "RET"
  t.settle()
end

local function current()
  return t.lua [[
    local b = ned.buffer.current()
    return b.name .. " " .. (b.path or "-")
  ]]
end

local config = t.lua "return ned.dirs.config"
t.open(t.file("a.txt", "a\n"))

t.eq(read "init.lua", nil, "the harness starts without an init.lua")
run "settings.open_init"
t.eq(current(), "init.lua " .. config .. "/init.lua", "init.lua in the selected window")
local template = read "init.lua"
t.ok(template and template:find("^%-%- ned's init%.lua"), "the template is written: " .. tostring(template))
t.eq(t.lua [[ return ned.buffer.current():text() ]], template, "and shown as written")
t.eq(t.lua "return #ned.window.list()", 1, "in the selected window, as find-file shows a file")
local examples = {}
for line in template:gmatch "[^\n]+" do
  examples[#examples + 1] = line:match "^%-%- (ned%..*)$"
end
t.eq(#examples, 3, "a key scheme, line numbers and a key binding")
t.lua(table.concat(examples, "\n"))
t.eq(t.lua [[ return ned.option.get("ui.line_numbers") ]], "absolute", "the option's example is no default")
t.lua [[ ned.option.reset("ui.line_numbers") ]]

t.keys "C-x b"
t.type "a.txt"
t.keys "RET"
t.lua [[ ned.spawn(function() ned.buffer.get("init.lua"):kill() end) ]]
t.settle()
write("init.lua", 'ned.option.set("keys.key_hints", true)\n')
run "settings.open_init"
t.eq(t.lua [[ return ned.buffer.current():text() ]], 'ned.option.set("keys.key_hints", true)\n')

t.eq(read "settings.toml", nil)
run "settings.open_file"
t.eq(current(), "settings.toml " .. config .. "/settings.toml", "the settings file in the selected window")
t.eq(read "settings.toml", nil, "a missing settings.toml is not written by opening it")

t.keys "C-x b"
t.type "a.txt"
t.keys "RET"
run "settings.menu"
local screen = t.screen()
t.ok(screen:find("f  settings.toml", 1, true), screen)
t.ok(screen:find("i  init.lua", 1, true), screen)
t.ok(screen:find("L  reload init.lua", 1, true), screen)
t.keys "i"
t.settle()
t.eq(current(), "init.lua " .. config .. "/init.lua", "`i` in the settings menu visits init.lua")
t.keys "C-x b"
t.type "a.txt"
t.keys "RET"
run "settings.menu"
t.keys "f"
t.settle()
t.eq(current(), "settings.toml " .. config .. "/settings.toml", "`f` visits settings.toml")

t.lua [[ ned.option.set("keys.key_hints", false) ]]
run "settings.menu"
t.keys "L"
t.settle()
t.eq(t.lua [[ return ned.option.get("keys.key_hints") ]], true, "`L` ran init.lua again")
t.keys "C-g"

write("init.lua", 'ned.option.set("keys.key_hints", false)\n')
run "settings.reload"
t.eq(t.lua [[ return ned.option.get("keys.key_hints") ]], false, "M-x settings.reload ran the new init.lua")
