-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: proc
-- Language server completion inserts the chosen result and activates requested snippet fields.

local t = ned.test
t.scheme "ned-adv360"

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what)
end

local response = [=[{"isIncomplete":false,"items":[
  {"label":"candidate_0","insertTextFormat":2,"textEdit":{"range":{"start":{"line":10,"character":4},
   "end":{"line":10,"character":7}},"newText":"candidate_${1:field}$0"},
   "additionalTextEdits":[
     {"range":{"start":{"line":10,"character":4},"end":{"line":10,"character":4}},"newText":"["},
     {"range":{"start":{"line":10,"character":7},"end":{"line":10,"character":7}},"newText":"]"}]},
  {"label":"candidate_1"}]}]=]
t.lua [[ ned.opt.lsp.snippets = true ]]
t.lua(([[ ned.lsp.register { name = "fake", modes = { "rust" },
          cmd = { %q, "--answer", %q, "--capability", 'completionProvider={}' } }
          ned.lsp.enable(true) ]]):format(t.lsp.server(), "textDocument/completion=" .. response))
t.file("src/main.rs", string.rep("\n", 10) .. "    can\n")
t.open "src/main.rs"
wait_for(function()
  return t.lua [[ local s = ned.lsp.server(ned.buffer.current()); return s ~= nil and s.status == "running" ]]
end, "the server")
t.ok(t.screen():find("\u{ea86}", 1, true), "the mode line shows the server's mark")

t.lua [[ _G.other_completion_view = ned.view.current(); other_completion_view:set_selections({ 0 }) ]]
t.lua [[ ned.window.current():split("right") ]]
t.lua [[ local v = ned.view.current(); if v == other_completion_view then
  for _, other in ipairs(ned.view.list()) do if other.buffer == v.buffer and other ~= v then other:select(); break end end
end ]]
t.keys "t"
t.lua [[ local v = ned.view.current()
         v:set_selections({ v.buffer:pos { line = 11, col = 7 }, v.buffer:len() }) ]]
t.keys "C-f"
wait_for(function()
  local rows = t.buffer("completion-popup")
  return rows ~= nil and rows:find("candidate_1", 1, true) ~= nil
end, "the server's items in the popup")
t.keys "TAB"
t.settle()
t.eq(t.buffer("main.rs"):match("[^\n]*\n$"), "    [candidate_field]\n", "the first item's edit replaced `can`")

t.eq(t.lua "return other_completion_view:selections()[1].head", 0, "completion preserves the other window's cursor")
local field = t.lua [[ local v = ned.view.current(); local s = v:selections()[1]
                       return v.buffer:text():sub(math.min(s.mark,s.head)+1, math.max(s.mark,s.head)) ]]
t.eq(field, "field", "the invoking split selects the snippet's first field")
t.ok(t.lua [[ local v = ned.view.current(); local s = v:selections()
              return #s == 2 and s[1].primary and s[2].head == v.buffer:len() ]],
     "the other cursor follows the server's edits")
