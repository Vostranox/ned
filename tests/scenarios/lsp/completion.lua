-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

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
  {"label":"zzverbatim","insertTextFormat":2,"insertTextMode":1,"insertText":"${1|one,two\n名|}:$1$0"},
  {"label":"zzadjust","insertTextFormat":2,"insertTextMode":2,"insertText":"${1|one,two\n名|}:$1$0"},
  {"label":"candidate_1"}]}]=]
t.lua [[ ned.opt.lsp.snippets = true ]]
t.lua(([[ ned.lsp.register { name = "fake", modes = { "rust" },
          cmd = { %q, "--answer", %q, "--capability", 'completionProvider={}' } }
          ned.lsp.enable(true) ]]):format(t.lsp.server(), "textDocument/completion=" .. response))
t.file("src/main.rs", string.rep("\n", 9) .. "\tcan\n    can\n")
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
         v:set_selections({ v.buffer:pos { line = 10, col = 4 },
                            v.buffer:pos { line = 11, col = 7 }, v.buffer:len() }, { primary = 2 }) ]]
t.keys "C-f"
wait_for(function()
  local rows = t.buffer("completion-popup")
  return rows ~= nil and rows:find("candidate_1", 1, true) ~= nil
end, "the server's items in the popup")
t.keys "TAB"
t.settle()
t.eq(t.buffer("main.rs"), string.rep("\n", 9) .. "\tcandidate_field\n    [candidate_field]\n",
     "both prefixes completed, the server's extra edits applied only once")

t.eq(t.lua "return other_completion_view:selections()[1].head", 0, "completion preserves the other window's cursor")
t.ok(t.lua [[ local v = ned.view.current(); local s = v:selections()
              for i = 1, 2 do
                local a, b = s[i].mark, s[i].head
                if not a or v.buffer:text():sub(math.min(a,b)+1, math.max(a,b)) ~= "field" then return false end
              end
              return true ]], "the invoking split selects both snippet fields")
t.ok(t.lua [[ local v = ned.view.current(); local s = v:selections()
              return #s == 3 and s[2].primary and s[3].head == v.buffer:len() ]],
     "the other cursor follows the server's edits")

-- The default is a single line. The server's indentation mode also applies
-- when a choice adds continuation lines to a field and its copy.
for _, mode in ipairs { "verbatim", "adjust" } do
  t.keys "TAB"
  local prefix = "zz" .. mode:sub(1, 1)
  t.lua(([[ local v = ned.view.current()
    v.buffer:replace(0, v.buffer:len(), %q)
    v:set_selections({4,12}, {primary=2})
  ]]):format("\t" .. prefix .. "\n    " .. prefix .. "\n"))
  t.keys "C-f"
  wait_for(function()
    local rows = t.buffer("completion-popup")
    return rows and rows:find("zz" .. mode, 1, true)
  end, mode)
  t.keys "TAB"
  t.settle()
  t.keys "t w o RET"
  t.settle()
  local function line(indent)
    local value = "two\n" .. (mode == "adjust" and indent or "") .. "名"
    return indent .. value .. ":" .. value .. "\n"
  end
  t.expect_text("main.rs", line("\t") .. line("    "))
end

-- Walking past the server's edit without typing still narrows the list.
-- The old replacement and its brackets no longer cover the new point.
t.keys "TAB"
local moved = string.rep("\n", 9) .. "\tcand\n    cand\n"
t.lua(([[ local v = ned.view.current()
  v.buffer:replace(0, v.buffer:len(), %q)
  v:set_selections({13, 22}, {primary=2})
]]):format(moved))
t.keys "C-f"
wait_for(function()
  local rows = t.buffer("completion-popup")
  return rows and rows:find("candidate_0", 1, true)
end, "the prefix edit before moving")
t.lua [[ ned.view.current():set_selections({14, 23}, {primary=2}) ]]
t.keys "TAB"
t.settle()
t.expect_text("main.rs", moved)
