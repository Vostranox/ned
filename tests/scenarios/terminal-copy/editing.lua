-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term, clip

local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then return end
t.resize(62, 22)
local received = t.file("keys", "")
local rows = "alpha beta\\r\\n\\r\\n\\r\\nlast target\\r\\n" .. ("x"):rep(100) .. " end\\r\\n"
local name = t.lua(([[
  term = ned.terminal.open { cmd = %s, name = "words", placement = "window" }
  return term:buffer().name
]]):format(t.source(t.recorder(received, rows))))
t.ok(t.term.wait_screen(name, "ready", 10000))

t.keys "C-s + < <"
local function word()
  return t.lua [[
    local w = ned.window.current()
    return w.buffer:text():sub(w:selections()[1].head + 1):match("^%S+")
  ]]
end
t.eq(word(), "last", "skip every blank row")
t.keys ">"
t.eq(word(), "beta")
t.keys "< < < <"
t.eq(word(), "end", "one word crosses a soft wrap")
t.keys ">"
t.eq(t.lua [[ return ned.window.current():selections()[1].head ]],
     t.lua [[ return ned.buffer.current():text():find("xxx") - 1 ]])

t.lua [[
  ned.window.current():set_selections({{mark=0, head=5}, {mark=6, head=10}}, {region="active"})
]]
t.keys "ESC"
t.eq(t.lua [[ return #ned.window.current():selections() ]], 1)
t.eq(t.lua [[ return ned.window.current():selections()[1].mark ]], 0)
t.keys "ESC"
t.eq(t.lua [[ return term:state() ]], "copy")
t.lua [[ ned.kill.new("newest") ]]
t.ext("clip", "wait_for", "newest")
t.ext("clip", "copy_elsewhere", "different")
t.keys "u"
t.eq(t.term.wait_bytes(received, "newest", 10000), "newest")
t.keys "C-s M-x clipboard.paste RET"
t.eq(t.term.wait_bytes(received, "newestdifferent", 10000), "newestdifferent")
t.eq(t.lua [[ return term:state() ]], "char")
