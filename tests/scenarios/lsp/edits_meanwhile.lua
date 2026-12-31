-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- ext: proc
-- Late completion and formatting replies must preserve intervening edits.

local t = ned.test
t.scheme "ned-adv360"

local function wait_for(ready, what, step)
  step = step or t.settle
  for _ = 1, 1500 do
    step()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what)
end

local SERVER = [=[
dir=$1
cr=$(printf '\r')
len=0
while IFS= read -r line; do
  line=${line%"$cr"}
  case $line in
    Content-Length:*) len=${line#Content-Length: } ;;
    '')
      body=$(dd bs=1 count="$len" 2>/dev/null)
      head=$(printf '%s' "$body" | cut -c1-200)
      id=$(printf '%s' "$head" | sed -n 's/^{"jsonrpc":"2.0","id":\([0-9][0-9]*\),"method".*/\1/p')
      method=$(printf '%s' "$head" | sed -n 's/^{"jsonrpc":"2.0",\("id":[0-9]*,\)\{0,1\}"method":"\([^"]*\)".*/\2/p')
      [ "$method" = exit ] && exit 0
      if [ -n "$id" ]; then
        name="$dir/$(printf '%s' "$method" | tr '/' '_')"
        if [ -f "$name.hold" ]; then
          echo "$id" > "$name.hold"
          while [ -f "$name.hold" ]; do sleep 0.02; done
        fi
        if [ -f "$name.json" ]; then result=$(cat "$name.json"); else result=null; fi
        reply=$(printf '{"jsonrpc":"2.0","id":%s,"result":%s}' "$id" "$result")
        printf 'Content-Length: %s\r\n\r\n%s' "$(printf '%s' "$reply" | wc -c | tr -d ' ')" "$reply"
      fi ;;
  esac
done
]=]

local function serve(root, file)
  local script = t.file("scripted-server.sh", SERVER)
  t.lua(([[ ned.lsp.register { name = "scripted", modes = { "rust" }, cmd = { "sh", %q, %q } }
            ned.opt.format.with = "server"
            ned.lsp.enable(true) ]]):format(script, root .. "/answers"))
  t.open(file)
  wait_for(function()
    return t.lua [[ local s = ned.lsp.server(ned.buffer.current()); return s ~= nil and s.status == "running" ]]
  end, "the server")
end

local function put(line, col)
  t.lua(("local v = ned.view.current(); v:set_selections({ v.buffer:pos { line = %d, col = %d } })"):format(line, col))
end

t.file(".project", "")
local main = t.file("src/main.rs", "fn main() {\n    foo bar\n}\n")
local root = main:match("^(.*)/src/main%.rs$")
t.file("answers/initialize.json", [[{"capabilities":{"positionEncoding":"utf-16",
  "textDocumentSync":{"openClose":true,"change":2,"save":true},"completionProvider":{},
  "documentFormattingProvider":true,"codeActionProvider":true},"serverInfo":{"name":"scripted"}}]])
t.file("answers/textDocument_completion.json", [[{"isIncomplete":false,"items":[{"label":"foobaz",
  "insertText":"foobaz","additionalTextEdits":[{"range":{"start":{"line":0,"character":0},
  "end":{"line":0,"character":0}},"newText":"use x;\n"}]}]}]])
serve(root, "src/main.rs")

put(2, 7)
t.keys "t C-f"
wait_for(function()
  local rows = t.buffer("completion-popup")
  return rows ~= nil and rows:find("foobaz", 1, true) ~= nil
end, "the item")
t.type "b"
t.keys "TAB ESC"
t.settle()
t.eq(t.buffer("main.rs"), "use x;\nfn main() {\n    foobaz bar\n}\n", "the typed symbol, and nothing after it")

local two = t.file("src/two.rs", "fn two() {\n    foo\n}\n")
t.open(two)
wait_for(function() return t.lua "return ned.lsp.server(ned.buffer.current()) ~= nil" end, "the attachment")
put(2, 7)
t.keys "t C-f"
wait_for(function()
  local rows = t.buffer("completion-popup")
  return rows ~= nil and rows:find("foobaz", 1, true) ~= nil
end, "the item for two.rs")
t.lua [[ ned.buffer.current():insert(0, "// header\n") ]]
t.keys "TAB ESC"
t.settle()
t.eq(t.buffer("two.rs"), "use x;\n// header\nfn two() {\n    foobaz\n}\n", "the header stays")

t.file("answers/textDocument_completion.json", [[{"isIncomplete":false,"items":[{"label":"foobaz",
  "insertText":"foobaz(","additionalTextEdits":[{"range":{"start":{"line":1,"character":7},
  "end":{"line":1,"character":7}},"newText":")"}]}]}]])
local three = t.file("src/three.rs", "fn three() {\n    foo\n}\n")
t.open(three)
wait_for(function() return t.lua "return ned.lsp.server(ned.buffer.current()) ~= nil" end, "the attachment")
put(2, 7)
t.keys "t C-f"
wait_for(function()
  local rows = t.buffer("completion-popup")
  return rows ~= nil and rows:find("foobaz", 1, true) ~= nil
end, "the item for three.rs")
t.type "b"
t.keys "TAB ESC"
t.settle()
t.eq(t.buffer("three.rs"), "fn three() {\n    foobaz()\n}\n", "the closing bracket after the typed b")

local function read(path)
  local f = assert(io.open(path))
  local text = f:read("a")
  f:close()
  return text
end

local whole = '{"start":{"line":0,"character":0},"end":{"line":4,"character":0}}'
t.file("answers/textDocument_formatting.json",
  ('[{"range":%s,"newText":"fn a() {\\n}\\n\\nfn b() { }\\n"}]'):format(whole))
local hold = t.file("answers/textDocument_formatting.hold", "")
local function format_requested()
  return read(hold) ~= ""
end

local fmt = t.file("src/fmt.rs", "fn a() {   \n}\n\nfn b() {}\n")
t.open(fmt)
wait_for(function() return t.lua "return ned.lsp.server(ned.buffer.current()) ~= nil" end, "the attachment")
t.keys "M-x"
t.type "format.buffer"
t.keys "RET"
wait_for(format_requested, "the formatting request")
put(1, 11)
t.keys "t"
t.type "x"
t.keys "ESC"
t.eq(t.buffer("fmt.rs"), "fn a() {   x\n}\n\nfn b() {}\n", "typed while formatting is pending")
assert(os.remove(hold))
wait_for(function()
  return (t.buffer("Messages") or ""):find("Nothing formatted: the text changed meanwhile", 1, true)
end, "the conflicting formatting reply")
t.eq(t.buffer("fmt.rs"), "fn a() {   x\n}\n\nfn b() {}\n", "one conflict discards the whole formatting result")

-- Run the editor without letting settle advance the manual clock to the save deadline.
local function wait_live(ready, what)
  wait_for(ready, what, function() t.advance(0) end)
end

local formatted = "fn s() {\n    let y = 1;\n}\n"
t.file("answers/textDocument_formatting.json", ('[{"range":%s,"newText":"fn s() {\\n    let y = 1;\\n}\\n"}]'):format(
  '{"start":{"line":0,"character":0},"end":{"line":3,"character":0}}'))
local saved = t.file("src/save.rs", "fn s() {\nlet y = 1;\n}\n")
t.lua [[ ned.opt.set { ["lsp.format_on_save"] = true } ]]
t.open(saved)
wait_for(function() return t.lua "return ned.lsp.server(ned.buffer.current()) ~= nil" end, "the attachment")
put(2, 0)
t.keys "t"
t.type " "
t.keys "ESC C-x C-s"
wait_live(function() return t.lua "return not ned.buffer.current().modified" end, "the save")
t.eq(t.buffer("save.rs"), formatted, "formatted before the save")
t.eq(read(saved), formatted, "and saved so")

t.file(hold, "")
put(1, 0)
t.keys "t"
t.type "// note\n"
t.keys "ESC C-x C-s"
wait_live(format_requested, "the formatting request on save")
t.advance(2999)
t.eq(read(saved), formatted, "still waiting for the server before the deadline")
t.advance(1)
wait_live(function() return t.lua "return not ned.buffer.current().modified" end, "the late save")
t.eq(read(saved), "// note\n" .. formatted, "saved unformatted")
t.ok(t.buffer("Messages"):find("did not format in time", 1, true), t.buffer("Messages"))
assert(os.remove(hold))

t.file("answers/textDocument_completion.json", [[{"isIncomplete":true,"items":[
  {"label":"query_one"},{"label":"query_two"}]}]])
t.keys "M->"
t.keys "t"
t.type "qu"
t.keys "C-f"
wait_for(function()
  return (t.buffer("completion-popup") or ""):find("query_one", 1, true)
end, "an incomplete list")
t.file("answers/textDocument_completion.json", [[{"isIncomplete":false,"items":[
  {"label":"query_three"},{"label":"query_four"}]}]])
t.type "e"
wait_for(function()
  return (t.buffer("completion-popup") or ""):find("query_three", 1, true)
end, "an updated completion list")
t.keys "C-g"

t.keys "ESC"
t.file("answers/textDocument_completion.json", [[{"isIncomplete":false,"items":[{"label":"foobaz",
  "insertText":"foobaz","additionalTextEdits":[{"range":{"start":{"line":0,"character":4},
  "end":{"line":0,"character":7}},"newText":"lib"}]}]}]])
local four = t.file("src/four.rs", "use old;\nfn four() {\n    foo\n}\n")
t.open(four)
wait_for(function() return t.lua "return ned.lsp.server(ned.buffer.current()) ~= nil" end, "the attachment")
put(3, 7)
t.keys "t C-f"
wait_for(function()
  local rows = t.buffer("completion-popup")
  return rows ~= nil and rows:find("foobaz", 1, true) ~= nil
end, "the item for four.rs")
t.lua [[ ned.buffer.current():replace(5, 6, "w") ]]
t.keys "TAB"
t.settle()
t.eq(t.buffer("four.rs"), "use owd;\nfn four() {\n    foo\n}\n", "the edited import stays, the item is refused")
t.ok(t.buffer("Messages"):find("The text to complete is gone", 1, true), t.buffer("Messages"))

t.keys "ESC"
local safe = t.file("src/safe.rs", "fn important() {}\npu\n")
t.open(safe)
wait_for(function() return t.lua "return ned.lsp.server(ned.buffer.current()) ~= nil" end, "the attachment")
t.file("answers/textDocument_completion.json", [=[[
  {"label":"publish","textEdit":{"range":{"start":{"line":0,"character":0},
    "end":{"line":2,"character":0}},"newText":"publish"}}
]]=])
put(2, 2)
t.keys "t C-f"
wait_for(function() return (t.buffer("completion-popup") or ""):find("publish", 1, true) end, "publish")
t.type "bl"
t.keys "TAB ESC"
t.settle()
local expected = "fn important() {}\npublish\n"
t.eq(t.buffer("safe.rs"), expected, "ignore a replacement spanning the file, keep the completion")

t.file("answers/textDocument_formatting.json", [=[[
  {"range":{"start":{"line":0,"character":7},"end":{"line":0,"character":3}},"newText":"bad"}
]]=])
t.keys "M-x format.buffer RET"
wait_for(function()
  return (t.buffer("Messages") or ""):find("ends before it starts", 1, true)
end, "the reversed edit")
t.eq(t.buffer("safe.rs"), expected)

t.file("answers/textDocument_formatting.json", [=[[
  {"range":{"start":{"line":0,"character":0},"end":{"line":2,"character":0}},"newText":""}
]]=])
t.keys "C-x C-s"
wait_live(function() return t.lua "return not ned.buffer.current().modified" end, "the unformatted save")
t.eq(read(safe), expected)
t.ok(t.buffer("Messages"):find("returned no text for nonblank input", 1, true), t.buffer("Messages"))

local action = t.file("answers/textDocument_codeAction.hold", "")
t.file("answers/textDocument_codeAction.json", [=[[
  {"title":"Make public","kind":"quickfix","command":{"title":"Make public","command":"public"}}
]]=])
t.lua [[ ned.spawn(function()
  pcall(ned.command.run, "lsp.code_actions")
  _G.action_done = true
end) ]]
wait_for(function() return read(action) ~= "" end, "the code action request")
t.advance(300)
t.open(t.file("notes.txt", "more\n"))
assert(os.remove(action))
wait_for(function() return t.lua "return _G.action_done" or t.screen():find("Pick an action", 1, true) end,
  "the reply in another buffer")
t.ok(not t.screen():find("Pick an action", 1, true), t.screen())
