-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Saving settings.toml adds its schema directive on the first line and preserves line endings.

local t = ned.test
t.area_keys()
local config = t.lua "return ned.dirs.config"
local function read(name)
  local f = io.open(config .. "/" .. name, "rb")
  if f == nil then
    return nil
  end
  local text = f:read "a"
  f:close()
  return text
end
local function run(command)
  t.keys "M-x"
  t.type(command)
  t.keys "RET"
  t.settle()
end

run "settings.open_file"
local text = t.lua "return ned.buffer.current():text()"
t.eq(text:match "^[^\n]*", "#:schema ./settings.schema.json", "a new settings.toml names the schema")
t.ok(text:find("\nversion = 1\n", 1, true), "the template gives the file's version")
t.eq(read "settings.toml", nil, "and is not written until it is saved")
t.ok((read "settings.schema.json" or ""):find('"title": "ned settings.toml"', 1, true), "the schema is written")
t.lua [[ ned.spawn(function() ned.buffer.current():kill() end) ]]
t.settle()

local f = assert(io.open(config .. "/settings.toml", "wb"))
f:write "# mine\n[ui]\nline_numbers = \"absolute\"\n"
f:close()
os.remove(config .. "/settings.schema.json")
t.lua [[ ned.opt.prompt.layout = "list" ]]
run "settings.change"
t.type "font.size"
t.keys "RET"
t.type "13"
t.keys "RET"
t.settle()
run "settings.save"
t.keys "y"
t.settle()
local saved = read "settings.toml" or ""
t.eq(saved:match "^[^\n]*", "#:schema ./settings.schema.json", "settings.save puts the schema first:\n" .. saved)
t.ok(saved:find("# mine\n", 1, true) and saved:find('line_numbers = "absolute"', 1, true), "the rest is kept:\n" .. saved)
t.ok(saved:find("size = 13", 1, true), "with the change:\n" .. saved)
t.ok(read "settings.schema.json" ~= nil, "the schema is written again")

local function change_size(size)
  run "settings.change"
  t.type "font.size"
  t.keys "RET"
  t.type(size)
  t.keys "RET"
  t.settle()
  run "settings.save"
  t.keys "y"
  t.settle()
end

f = assert(io.open(config .. "/settings.toml", "wb"))
f:write "[ui]\r\nline_numbers = \"absolute\"\r\n[font]\r\nsize = 13\r\n"
f:close()
change_size "14"
saved = read "settings.toml" or ""
local _, lines = saved:gsub("\n", "")
local _, crlf = saved:gsub("\r\n", "")
t.eq(saved:match "^[^\r\n]*", "#:schema ./settings.schema.json")
t.ok(crlf == 0 or crlf == lines, "one kind of line end:\n" .. saved)
t.ok(saved:find('line_numbers = "absolute"', 1, true), "the rest is kept:\n" .. saved)
f = assert(io.open(config .. "/settings.toml", "wb"))
f:write "#:schema https://example.com/mine.json\n[ui]\n[font]\nsize = 14\n"
f:close()
change_size "15"
saved = read "settings.toml" or ""
t.eq(saved:match "^[^\n]*", "#:schema https://example.com/mine.json", "the user's schema")
t.ok(not saved:find("./settings.schema.json", 1, true), "and no second one:\n" .. saved)

os.remove(config .. "/settings.schema.json")
t.mkdir(config .. "/settings.schema.json/in-the-way")
change_size "16"
t.ok((read "settings.toml" or ""):find("size = 16", 1, true), "the settings are saved")
t.expect_echo_match "^Saved 1 setting to .*; Cannot write .*settings%.schema%.json"
run "settings.save"
t.expect_echo_match "^No unsaved settings"
