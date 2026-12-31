-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Refused keys appear in command errors only outside masked prompts.

local t = ned.test
t.scheme "emacs"
local ok, err = t.config [[
  ned.keys.unset("global", "M-j")
  ned.keys.unset("global", "M-u")
  ned.keymap.set("global", "<f3>", "edit.zap_to_char")
  ned.keymap.set("global", "<f4>", "select.match_inside")
  ned.keymap.set("global", "<f5>", "jump.line")
  ned.keymap.set("global", "<f6>", "replace.query")
  ned.keymap.set("global", "<f7>", "search.forward")
  ned.keymap.set("search", "<f8>", "isearch.quote_char")
]]
t.ok(ok, err)
t.open(t.file("a.c", "one one\ntwo\nthree\n"))

local function messages() return t.buffer "Messages" or t.buffer "*Messages*" or "" end

local function refuse(keys, from)
  t.keys("<f3> " .. keys[1])
  t.settle()
  t.keys("<f4> " .. keys[2])
  t.settle()
  t.keys("<f5> " .. keys[3])
  t.settle()
  t.keys "C-g"
  t.settle()
  t.lua [[
    for _, v in ipairs(ned.view.list()) do v:set_selections({ { mark = 0, head = 0 } }) end
  ]]
  t.keys "<home> <f6>"
  t.type(from)
  t.keys "RET"
  t.type "Y"
  t.keys "RET"
  t.settle()
  t.ok(t.screen():find("Query replac", 1, true), t.screen())
  t.keys(keys[4])
  t.settle()
  t.keys("<f7> <f8> " .. keys[5])
  t.settle()
  t.keys "C-g"
  t.settle()
end

refuse({ "Q", "9", "Z", "M-j", "M-k" }, "one")
local log = messages()
for _, said in ipairs {
  'Search failed: "Q"', "Unknown text object: 9", "No such candidate: Z", "M-j is undefined", "M-k is no character",
} do
  t.ok(log:find(said, 1, true), said .. " in a file:\n" .. log)
end

local before = #log
t.lua [[
  task = ned.spawn(function() secret = ned.prompt.text { prompt = "Password: ", masked = true } end)
]]
t.settle()
t.type "ab"
refuse({ "W", "8", "V", "M-u", "M-h" }, "*")
log = messages():sub(before + 1)
local named = {}
for _, key in ipairs { '"W"', ": 8", ": V", "M%-u", "M%-h" } do
  if log:find(key) then
    named[#named + 1] = key
  end
end
t.eq(table.concat(named, " "), "", "the keys that Messages names:\n" .. log)
for _, said in ipairs {
  "Search failed", "Unknown text object", "No such candidate", "The key is undefined", "The key is no character",
} do
  t.ok(log:find(said, 1, true), said .. " for a password:\n" .. log)
end
t.eq(t.buffer "Minibuf-1", "Password: **", "the password prompt is still open")
