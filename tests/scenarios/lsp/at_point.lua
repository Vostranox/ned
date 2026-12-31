-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- At-point replies update the selected window as they arrive and clear when point moves.

local t = ned.test
t.scheme "ned-adv360"
t.lua 'ned.opt.symbol.show = "buffer"'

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

t.file(".project", "")
local main = t.file("src/main.rs", "fn alpha() {}\n\nfn main() {\n    alpha();\n    alpha();\n}\n")
local function uri(path)
  return "file://" .. (path:find("^/") and "" or "/") .. path
end
local function range(line, from, to)
  return ('{"start":{"line":%d,"character":%d},"end":{"line":%d,"character":%d}}'):format(line, from, line, to)
end
local function item(name, line, from, to)
  return ('{"name":"%s","kind":12,"uri":"%s","range":%s,"selectionRange":%s}'):format(
    name, uri(main), range(line, 0, 13), range(line, from, to))
end
local answers = {
  ["textDocument/signatureHelp"] = '{"signatures":[{"label":"fn alpha(x: i32)","parameters":[{"label":"x: i32"}]}],'
    .. '"activeSignature":0,"activeParameter":0}',
  ["textDocument/documentHighlight"] = ("[{\"range\":%s},{\"range\":%s},{\"range\":%s}]"):format(
    range(0, 3, 8), range(3, 4, 9), range(4, 4, 9)),
  ["textDocument/codeAction"] = '[{"title":"Inline alpha","kind":"refactor.inline"}]',
  ["textDocument/prepareCallHierarchy"] = "[" .. item("alpha", 0, 3, 8) .. "]",
  ["callHierarchy/incomingCalls"] = ('[{"from":%s,"fromRanges":[%s]}]'):format(item("main", 2, 3, 7), range(3, 4, 9)),
  ["callHierarchy/outgoingCalls"] = "[]",
  ["textDocument/prepareTypeHierarchy"] = "[" .. item("Alpha", 0, 3, 8) .. "]",
  ["typeHierarchy/supertypes"] = "[" .. item("Base", 0, 3, 8) .. "]",
  ["typeHierarchy/subtypes"] = "[]",
}
local cmd = { t.lsp.server(), "--quiet" }
for method, answer in pairs(answers) do
  cmd[#cmd + 1] = "--answer"
  cmd[#cmd + 1] = method .. "=" .. answer
end
for _, capability in ipairs({ 'signatureHelpProvider={"triggerCharacters":["("]}', "documentHighlightProvider=true",
  "codeActionProvider=true", "callHierarchyProvider=true", "typeHierarchyProvider=true" }) do
  cmd[#cmd + 1] = "--capability"
  cmd[#cmd + 1] = capability
end
local quoted = {}
for i, arg in ipairs(cmd) do
  quoted[i] = ("%q"):format(arg)
end
t.lua(([[ ned.lsp.register { name = "fake", modes = { "rust" }, cmd = { %s } }
          ned.lsp.enable(true) ]]):format(table.concat(quoted, ", ")))
t.open "src/main.rs"
wait_for(function()
  return t.lua [[ local s = ned.lsp.server(ned.buffer.current()); return s ~= nil and s.status == "running" ]]
end, "the server")

local function put(line, col)
  t.lua(("local v = ned.view.current(); v:set_selections({ v.buffer:pos { line = %d, col = %d } })"):format(line, col))
end
local function run(command)
  t.keys "M-x"
  t.type(command)
  t.keys "RET"
end

put(4, 6)
run "lsp.hover"
wait_for(function() return t.buffer("hover") ~= nil end, "the documentation")
t.eq(t.buffer("hover"), "ned-test hover", "the server's hover, as it wrote it")
t.eq(t.lua "return ned.buffer.current().name", "main.rs", "point stays in its window")

run "lsp.signature"
wait_for(function() return (t.echo() or ""):find("fn alpha", 1, true) ~= nil end, "the signature")
t.eq(t.echo(), "fn alpha(x: i32)")

run "lsp.call_hierarchy"
local function at()
  return t.lua [[ local v = ned.view.current(); local p = v.buffer:line_col(v:selections()[1].head)
                  return v.buffer.name .. ":" .. p.line .. ":" .. p.col ]]
end
wait_for(function() return at() == "main.rs:3:3" end, "the one caller, visited")

run "lsp.type_hierarchy"
wait_for(function() return at() == "main.rs:1:3" end, "the one supertype, visited")
t.keys "M-,"
t.settle()
t.eq(at(), "main.rs:3:3", "back from the supertype")
t.keys "M-,"
t.settle()
t.eq(at(), "main.rs:4:6", "back from the caller")

t.lua [[ ned.menus.edit("lsp.menu", { ["lsp.list"] = { key = "v", text = "View servers" } }) ]]
run "lsp.menu"
t.ok(t.screen():find("View servers", 1, true), t.screen())
t.ok(not t.screen():find("Retry server lookup", 1, true), t.screen())
t.keys "v"
wait_for(function() return t.buffer("lsp servers") ~= nil end, "the servers' list, from the bar's menu")
t.lua [[
  for _, v in ipairs(ned.view.list()) do
    if v.buffer.name == "main.rs" then
      v:select()
    end
  end
]]
t.keys "C-x 1"
t.settle()

-- Jumping back already put point on the first call. Move onto it with at-point enabled.
put(3, 3)
t.lua "ned.opt.lsp.at_point = true"
put(4, 6)
t.advance(600)
local function has_signature()
  return (t.echo() or ""):find("fn alpha", 1, true) ~= nil
end
wait_for(has_signature, "the signature at point")
local function has_bulb()
  return t.screen():find("lsp *", 1, true) ~= nil or t.screen():find("\u{ea86} \u{f0eb}", 1, true) ~= nil
end
wait_for(has_bulb, "the bar's lightbulb")
local highlights = [[ return #ned.decor.namespace("lsp-highlight"):get(ned.buffer.current()) ]]
wait_for(function() return t.lua(highlights) == 3 end, "the three occurrences")
t.keys "M->"
t.eq(t.lua(highlights), 0, "gone once point leaves the symbol")
-- The motion cleared the previous echo. Both replies about the new line must arrive before the split.
t.advance(500)
wait_for(function() return has_bulb() and has_signature() end, "the bulb and signature on the new line")

t.keys "C-x 2"
t.lua [[
  local current = ned.view.current()
  for _, view in ipairs(ned.view.list()) do
    if view ~= current then
      other = view
    end
  end
  other:set_buffer(ned.buffer.create { name = "output", text = string.rep("line\n", 200) })
]]
put(4, 6)
t.ok(not has_signature(), "no signature yet: " .. tostring(t.echo()))
local shown = false
for i = 1, 40 do
  t.lua(("other:set_selections({ %d })"):format(i * 5))
  t.advance(100)
  if i < 5 then
    t.ok(not has_signature(), "point has rested for only " .. i * 100 .. " ms")
  elseif has_signature() then
    shown = true
    break
  else
    t.proc.run("sleep", "0.02")
  end
end
t.ok(shown, "the signature while another window's point moves")
