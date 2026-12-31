-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: proc
-- Scripted language server responses drive symbol navigation and edits across files.

local t = ned.test
t.scheme "ned-adv360"
t.keys "C-M-."
t.expect_echo("No language server manages this buffer (lsp.start)")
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
local lib = t.file("src/lib.rs", "pub use crate::alpha;\n")
local symbols = t.file("src/symbols.rs", "mod outer {\n    fn alphabet() {}\n}\n")
local api = t.file("src/api.rs", "pub fn alpha() {}\n")
t.file("src/shadow.rs", "pub fn alpha() {}\n")
local function uri(path)
  return "file://" .. (path:find("^/") and "" or "/") .. path
end
local function range(line, from, to)
  return ('{"start":{"line":%d,"character":%d},"end":{"line":%d,"character":%d}}'):format(line, from, line, to)
end
local function json(s)
  return '"' .. s:gsub("\\", "\\\\"):gsub('"', '\\"'):gsub("\n", "\\n") .. '"'
end
local function edit(line, from, to, text)
  return ('{"range":%s,"newText":%s}'):format(range(line, from, to), json(text))
end
local function location(path, line, from, to)
  return ('{"uri":"%s","range":%s}'):format(uri(path), range(line, from, to))
end
local answers = {
  ["workspace/symbol"] = ('[{"name":"alpha","kind":12,"location":%s},'
    .. '{"name":"alphabet","kind":12,"containerName":"outer","location":%s}]'):format(
    location(main, 0, 3, 8), location(symbols, 1, 7, 15)),
  ["textDocument/definition"] = location(api, 0, 7, 12),
  ["textDocument/references"] = ("[%s,%s]"):format(location(main, 3, 4, 9), location(main, 4, 4, 9)),
  ["textDocument/rename"] = ('{"changes":{"%s":[%s,%s,%s],"%s":[%s]}}'):format(
    uri(main), edit(0, 3, 8, "beta"), edit(3, 4, 9, "beta"), edit(4, 4, 9, "beta"), uri(lib), edit(0, 15, 20, "beta")),
  ["textDocument/codeAction"] = ('[{"title":"Add a note","kind":"quickfix","edit":%s},'
    .. '{"title":"Add a note","kind":"quickfix","edit":%s}]'):format(
    ('{"changes":{"%s":[%s]}}'):format(uri(main), edit(1, 0, 0, "// wrong note\n")),
    ('{"changes":{"%s":[%s]}}'):format(uri(main), edit(1, 0, 0, "// note\n"))),
  ["textDocument/formatting"] = ('[{"range":%s,"newText":%s}]'):format(
    '{"start":{"line":0,"character":0},"end":{"line":7,"character":0}}',
    json("fn beta() { }\n// note\n\nfn main() {\n    beta();\n    beta();\n}\n")),
  ["textDocument/rangeFormatting"] = ('[{"range":%s,"newText":%s}]'):format(
    '{"start":{"line":0,"character":0},"end":{"line":42,"character":0}}', json("fn beta() {}\n")),
}
local cmd = { t.lsp.server(), "--quiet", "--log-requests" }
for method, answer in pairs(answers) do
  cmd[#cmd + 1] = "--answer"
  cmd[#cmd + 1] = method .. "=" .. answer
end
for _, capability in ipairs({ "definitionProvider", "referencesProvider", "renameProvider", "codeActionProvider",
  "documentFormattingProvider", "documentRangeFormattingProvider", "workspaceSymbolProvider" }) do
  cmd[#cmd + 1] = "--capability"
  cmd[#cmd + 1] = capability .. "=true"
end
local quoted = {}
for i, arg in ipairs(cmd) do
  quoted[i] = ("%q"):format(arg)
end
t.lua(([[ ned.lsp.register { name = "scripted", modes = { "rust" }, cmd = { %s } }
          ned.lsp.enable(true) ]]):format(table.concat(quoted, ", ")))
t.open "src/main.rs"
wait_for(function()
  return t.lua [[ local s = ned.lsp.server(ned.buffer.current()); return s ~= nil and s.status == "running" ]]
end, "the server")

local function at()
  return t.lua [[ local v = ned.view.current(); local p = v.buffer:line_col(v:selections()[1].head)
                  return v.buffer.name .. ":" .. p.line .. ":" .. p.col ]]
end
local function put(line, col)
  t.lua(("local v = ned.view.current(); v:set_selections({ v.buffer:pos { line = %d, col = %d } })"):format(line, col))
end

t.keys "M-x symbol.pick_project RET"
t.type "alphabet"
t.settle()
t.eq(t.lua "return ned.picker.session().current", nil, "the unvisited workspace symbol stays out of imenu")
t.keys "C-g"

t.lua [[ ned.opt.prompt.command_layouts = { ["symbol.search"] = "float" } ]]
put(4, 6)
t.lua [[ symbol_origin = ned.view.current() ]]
t.keys "C-M-."
wait_for(function() return (t.buffer("picker") or ""):find("alphabet  outer", 1, true) end, "the initial symbols")
t.eq(t.lua "return ned.picker.session().current", nil, "opening the picker leaves the rows unselected")
t.type "a"
wait_for(function() return (t.buffer("picker") or ""):find("alphabet  outer", 1, true) end, "the symbol rows")
local rows = t.buffer("picker")
t.ok(rows:find("main.rs:1", 1, true) and rows:find("symbols.rs:2", 1, true), rows)
t.eq(t.lua [[ local v = symbol_origin; local p = v.buffer:line_col(v:selections()[1].head)
              return v.buffer.name .. ":" .. p.line .. ":" .. p.col ]], "main.rs:1:3", "preview of the first row")
t.type "lp"
t.settle()
t.keys "C-n RET"
wait_for(function() return at() == "symbols.rs:2:7" end, "the chosen workspace symbol")
t.keys "M-> M-,"
t.eq(at(), "main.rs:4:6", "back from the workspace symbol, past the preview")

t.open(main)
put(4, 6)
t.keys "C-."
t.settle()
t.keys "a"
wait_for(function() return t.lua "local s = ned.picker.session(); return s and s.input == 'alpha'" end,
  "the identifier as the search input")
t.keys "C-g"
t.settle()
t.eq(at(), "main.rs:4:6", "cancelling the symbol preview restores point")
t.lua [[ ned.spawn(function()
  local queries = {}
  for _, r in ipairs(ned.lsp.request(ned.buffer.current(), "ned-test/requests", {})) do
    if r.method == "workspace/symbol" then queries[#queries + 1] = r.params.query end
  end
  _G.symbol_queries = table.concat(queries, ",")
end) ]]
wait_for(function() return t.lua "return _G.symbol_queries ~= nil" end, "the recorded queries")
t.eq(t.lua "return _G.symbol_queries", ",a,alp,alpha", "empty, typed and prefilled queries went to the server")


t.lua [[ ned.spawn(function() ned.index.files { paths = { "src/shadow.rs" } } end) ]]
wait_for(function() return t.buffer("Messages"):find("Indexed 1 file of Project", 1, true) end,
  "the competing indexed definition")
put(4, 6)
t.keys "M-."
wait_for(function() return at() == "api.rs:1:7" end, "the server location wins over both indexed definitions")
t.keys "M-,"
t.eq(at(), "main.rs:4:6", "back where the jump started")
t.keys "C-M-,"
t.eq(at(), "api.rs:1:7", "and forward again")
t.open(main)
t.keys "M-x jump.clear RET"
put(4, 6)
t.keys "M-/"
local listed = "src/main.rs\n4: alpha();\n5: alpha();\n"
wait_for(function() return t.buffer("references") == listed end, "the references and their lines")
t.keys ", RET"
wait_for(function() return at() == "main.rs:5:4" end, "the second reference")
t.keys "M-> M-,"
t.eq(at(), "main.rs:4:6", "back from a listed reference, past the preview")
t.keys "M-,"
t.expect_echo "No earlier jump"

t.inline_prompts()
t.lua 'ned.opt.symbol.show = "picker"'
put(4, 6)
t.keys "M-/"
wait_for(function() return (t.buffer("Minibuf-1") or ""):find("^References: ") end, "the xref picker")
t.type "rs:5:"
t.keys "RET"
wait_for(function() return at() == "main.rs:5:4" end, "the second reference, picked")
t.keys "M-,"
t.eq(at(), "main.rs:4:6", "back from the picked reference")
t.keys "C-M-,"
t.eq(at(), "main.rs:5:4", "forward to the picked reference")
t.lua 'ned.opt.symbol.show = "buffer"'

t.keys "M-x"
t.type "lsp.rename"
t.keys "RET"
t.type "beta"
t.keys "RET"
wait_for(function() return t.screen():find("The server wants to:", 1, true) ~= nil end, "the summary")
-- Absolute paths can wrap the summary at different columns.
local summary = t.screen():gsub("%s", "")
local edits = ("edit " .. lib .. " (1 change), edit " .. main .. " (3 changes)"):gsub("%s", "")
t.ok(summary:find(edits, 1, true), t.screen())
t.keys "y"
wait_for(function() return t.buffer("lib.rs") == "pub use crate::beta;\n" end, "the unvisited file's edit")
t.eq(t.buffer("main.rs"), "fn beta() {}\n\nfn main() {\n    beta();\n    beta();\n}\n")
t.expect_echo "Renamed `alpha' to `beta' in 2 files"

t.lua [[ ned.opt.prompt.inline_reveal = "typing" ]]
t.keys "M-x lsp.code_actions RET"
wait_for(function()
  local rows = t.lua [[ local s = ned.picker.session() return s and s.inline ]]
  return rows and rows:find("quickfix #1", 1, true)
end, "the choice")
t.eq(t.lua "return ned.picker.session().current", nil)
t.keys "<down>"
t.settle()
t.eq(t.lua "return ned.picker.session().current", "Add a note (quickfix #1)")
t.keys "<down>"
t.settle()
t.eq(t.lua "return ned.picker.session().current", "Add a note (quickfix #2)")
t.keys "RET"
wait_for(function() return t.buffer("main.rs"):find("// note", 1, true) ~= nil end, "the code action")
t.lua [[ ned.opt.prompt.inline_reveal = "always" ]]

t.lua [[ ned.option.set("format.with", "server", { mode = "rust" }) ]]
t.keys "M-x"
t.type "format.buffer"
t.keys "RET"
wait_for(function() return t.buffer("main.rs"):find("{ }", 1, true) ~= nil end, "the formatting")
t.expect_echo_match "^Formatted %d+ lines? with scripted %([%d%.]+ s%)$"
t.eq(t.buffer("main.rs"), "fn beta() { }\n// note\n\nfn main() {\n    beta();\n    beta();\n}\n")

local before = t.buffer("main.rs")
t.lua [[
  ned.view.current():set_selections({{mark = 0, head = #"fn beta() { }\n"}}, {region = "active"})
  ned.spawn(function()
    local ok, err = pcall(ned.command.run, "format.region")
    range_result = ok and "accepted" or err.message
  end)
]]
wait_for(function() return t.lua "return range_result ~= nil" end, "the range formatting reply")
t.eq(t.lua "return range_result", "The server sent a formatting edit past the end of the file")
t.eq(t.buffer("main.rs"), before, "formatting the first line keeps the next function")

local cpp = t.file("src/main.cpp", "struct Row { int value; };\nint get(Row row) { return row.value; }\n")
t.lua(([[ ned.lsp.register { name = "empty", modes = { "cpp" }, cmd = { %q, "--quiet",
  "--capability", "definitionProvider=true", "--answer", "textDocument/definition=[]",
  "--capability", "documentSymbolProvider=true", "--answer", "textDocument/documentSymbol=[]" } } ]])
  :format(t.lsp.server()))
t.open(cpp)
wait_for(function()
  return t.lua [[ local s = ned.lsp.server(ned.buffer.current()); return s and s.name == "empty" and s.status == "running" ]]
end, "the server with an empty definition answer")
t.lua [[ ned.opt.prompt.layout = "float" ]]
t.keys "M-x symbol.pick_project RET"
t.type "value"
wait_for(function() return (t.buffer("picker") or ""):find("value  Row", 1, true) end, "the member in the picker")
t.keys "C-g"
t.lua [[ ned.spawn(function()
  ned.index.files { paths = { "src/main.cpp" } }
  _G.cpp_index_ready = true
end) ]]
wait_for(function() return t.lua "return _G.cpp_index_ready" end, "the C++ index")
put(2, 31)
t.keys "M-."
wait_for(function() return at() == "main.cpp:1:17" end, "the field omitted by the server")
t.expect_echo_match "from the index"
