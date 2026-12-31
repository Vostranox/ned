-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A hand edit while the menu is open survives the save.
local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.prompt.command_layouts = { ["buffer.switch"] = "list" } ]]
t.keys "M-x"
t.type "settings.menu"
t.keys "RET c C"
t.keys "<home> C-k"
t.type "buffer.switch = float"
t.keys "RET"
t.eq(t.lua "return ned.opt.prompt.command_layouts['buffer.switch']", "float")

local function write(layout)
  t.lua(([=[
    ned.spawn(function()
      ned.fs.write(ned.dirs.config .. "/settings.toml", [[
[prompt.command_layouts]
"buffer.switch" = %q # mine
"command.execute" = "list" # my preference
]])
    end)
  ]=]):format(layout))
  t.settle()
end

local function read()
  t.lua [[ ned.spawn(function() saved = ned.fs.read(ned.dirs.config .. "/settings.toml") end) ]]
  t.settle()
  return t.lua "return saved"
end

write "inline"
local hand = read()
t.keys "C-g S y"
t.expect_echo_match "^Not saved: prompt%.command_layouts .*buffer%.switch"
t.eq(read(), hand)

write "list"
t.keys "S y"
local text = read()
t.ok(text:find('"buffer.switch" = "float" # mine', 1, true), text)
t.ok(text:find('"command.execute" = "list" # my preference', 1, true), text)
t.keys "C-g"

-- The old scheme supplied the original table. Switching does not give the
-- menu ownership of new entries added directly to the file.
t.scheme "emacs"
t.keys "M-x settings.change RET keys.fallbacks RET"
t.type ", C-j = RET"
t.keys "RET"
t.settle()
t.eq(t.lua "return ned.opt.keys.fallbacks['C-j']", "RET")
t.keys "M-x settings.change RET keys.scheme RET ned-adv360 RET"
t.settle()
t.eq(t.lua "return ned.opt.keys.scheme", "ned-adv360")
t.file(t.lua("return ned.dirs.config") .. "/settings.toml", text .. [[
[keys.fallbacks]
"C-o" = "TAB" # added by hand
]])
t.keys "M-x settings.save RET y"
t.settle()
text = read()
t.ok(text:find('"C-o" = "TAB" # added by hand', 1, true), text)
t.ok(text:find('C%-j"? = "RET"'), text)
