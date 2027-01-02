-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- ext: proc
-- Checkers run on visible buffers after an edit delay and discard superseded results.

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

local function pause(seconds)
  for _ = 1, seconds * 25 do
    t.settle()
    t.proc.run("sleep", "0.04")
  end
end

local function messages()
  return t.lua [[ local out = {}
    for _, d in ipairs(ned.lsp.diagnostics.get(ned.buffer.current())) do out[#out + 1] = d.message end
    return table.concat(out, " | ") ]]
end

local function put(line, col)
  t.lua(("local v = ned.view.current(); v:set_selections({ v.buffer:pos { line = %d, col = %d } })"):format(line, col))
end

t.file(".project", "")
local a = t.file("src/a.rs", "fn a() {}\n")
local b = t.file("src/b.rs", "fn b() {}\n")
local root = a:match("^(.*)/src/a%.rs$")
local runs = root .. "/runs.txt"
local release = runs .. ".release"
local hold = runs .. ".hold"
local pending = runs .. ".pending"
local slow = runs .. ".slow"
local function read(path)
  local f = io.open(path)
  if not f then
    return ""
  end
  local text = f:read("a")
  f:close()
  return text
end

local function checked()
  return (read(runs):gsub(root:gsub("%p", "%%%0") .. "/src/", ""))
end

local function checking()
  for _, label in ipairs(t.proc.jobs()) do
    if label == "checker lines" then return true end
  end
  return false
end

local function wait_slow()
  local text = t.buffer("b.rs")
  wait_for(function() return read(slow) == text and checking() end, "the slow checker to read " .. text)
end

local function wait_stopped()
  wait_for(function() return not checking() end, "the slow checker to stop")
  assert(os.remove(slow))
end

local script = ([[text=$(cat); echo "{file}" >> %q
if [ -f %q ]; then
  printf '\033[33m<stdin>:1:1: warning:\033[0m provisional\n\033[3'
  while [ ! -f %q ]; do sleep 0.02; done
  printf '1mmanifest\033[0m error\n'; exit 2
fi
if [ -f %q ]; then
  (while [ -f %q ]; do sleep 0.02; done; echo "<stdin>:1:1: error: late") &
  exit 0
fi
case "$text" in
  *slow*)
    echo "<stdin>:1:1: error: slow"
    echo "$text" > %q
    exec sleep 60 ;;
  *fast*) printf "\033[31m<stdin>:1:1: error: quick ${#text}\033[0m\n"; exit 1 ;;
  *) printf "\033[33m<stdin>:1:1: warning: quick ${#text}\033[0m\n" ;;
esac]]):format(runs, hold, release, pending, pending, slow)
t.lua(([[ ned.lsp.diagnostics.checker { name = "lines", languages = { "rust" }, command = { "sh", "-c", %q },
                                        problem_exits = { 1 } }
          ned.option.set("lsp.diagnostics", true)
          ned.option.set("lsp.diagnostics_inline", true) ]]):format(script))

t.open "src/a.rs"
wait_for(function() return messages() == "quick 9" end, "the shown buffer's check")
t.eq(t.lua [[ return ned.lsp.diagnostics.get(ned.buffer.current())[1].severity ]], "warning", "exit 0")

t.lua(([[ _G.visited = false
  ned.spawn(function()
    ned.buffer.visit(%q)
    _G.visited = true
  end) ]]):format(b))
wait_for(function() return t.lua "return _G.visited" end, "the visit")
pause(0.4)
t.eq(checked(), "a.rs\n", "no window shows b.rs: not checked yet")
t.open(b)
wait_for(function() return messages() == "quick 9" end, "the check once shown")
t.eq(checked(), "a.rs\nb.rs\n")

put(1, 9)
t.keys "t"
t.type " slow"
t.keys "ESC"
t.advance(800)
wait_slow()
put(1, 14)
t.keys "t <backspace> <backspace> <backspace> <backspace>"
t.type "fast"
t.keys "ESC"
t.advance(800)
wait_for(function() return messages() == "quick 14" end, "the newer check")
t.eq(t.lua [[ return ned.lsp.diagnostics.get(ned.buffer.current())[1].severity ]], "error", "exit 1")
wait_stopped()
t.eq(messages(), "quick 14", "the stopped check reports nothing")
t.ok(t.screen():find("quick 14", 1, true), "shown inline")

local function b_checks() return select(2, checked():gsub("b%.rs\n", "")) end
local before = b_checks()
put(1, 14)
t.keys "t"
t.type "x"
t.keys "ESC"
t.open(a)
t.advance(800)
pause(0.4)
t.eq(b_checks(), before, "hidden: the edit's check waits")
t.open(b)
wait_for(function() return messages() == "quick 15" end, "the edit's check once shown")
t.eq(b_checks(), before + 1)

local gate = assert(io.open(hold, "w"))
gate:close()
t.record_screens()
t.keys "M-x lsp.diagnostics_check RET"
wait_for(function() return (t.buffer("Messages") or ""):find("lines: warning: provisional", 1, true) end, "warning before exit")
t.ok((t.buffer("Messages") or ""):find("Checking b.rs with lines (sh)", 1, true), "the command names the checker")
t.eq(messages(), "quick 15", "the verified set stays while output is provisional")
gate = assert(io.open(release, "w"))
gate:close()
wait_for(function() return (t.buffer("Messages") or ""):find("previous diagnostics are stale", 1, true) end, "the checker failure")
t.ok((t.buffer("Messages") or ""):find("manifest error", 1, true), "the checker reports the operational error")
t.ok(t.screen():find("[stale] quick 15", 1, true), "the last warning is marked stale")
for _, screen in ipairs(t.screens()) do
  t.ok(not screen:find("\27", 1, true), "no colour escape reaches the screen\n" .. screen)
end
os.remove(hold)

t.lua [[
  ned.command.define("test.insert_then_check", {
    doc = "Insert text and check it in the same command.",
    run = function()
      ned.buffer.current():insert(0, "//")
      ned.command.run("lsp.diagnostics_check")
    end,
  })
]]
-- Let the explicit check finish before advancing the editor clock past the idle delay.
local before_insert = b_checks()
t.keys "M-x test.insert_then_check RET"
wait_for(function() return messages() == "quick 17" end, "the checker reading the inserted text",
  function() t.advance(0) end)
t.eq(t.lua [[ return ned.lsp.diagnostics.get(ned.buffer.current())[1].start ]], 0, "stdin already includes the insertion")
t.advance(800)
wait_for(function() return not checking() end, "the checkers to finish")
t.eq(b_checks(), before_insert + 1, "the same edit must not trigger another check on idle")

-- The wrapper exits successfully before its child reports a diagnostic.
assert(io.open(pending, "w")):close()
t.keys "M-x lsp.diagnostics_check RET"
local function incomplete()
  return (t.buffer("Messages") or ""):find("incomplete output", 1, true)
end
wait_for(function() return incomplete() or messages() == "" end, "the wrapper's exit")
assert(os.remove(pending))
t.eq(messages(), "quick 17", "incomplete output must not clear the verified set")
t.ok(incomplete(), "the checker reports incomplete output")
t.ok(t.screen():find("[stale] quick 17", 1, true), "the last diagnostic is marked stale")

-- Open before registering so no stdin checker watches this buffer yet.
t.open(t.file("src/first.lua", "return 0\n"))
t.settle()
t.lua(([[ ned.lsp.diagnostics.checker { name = "first", languages = { "lua" }, command = { "sh", "-c", %q } }
  ned.command.define("test.check_then_insert", {
    doc = "Edit immediately after requesting the first check.",
    run = function()
      ned.command.run("lsp.diagnostics_check")
      ned.buffer.current():insert(0, "--")
    end,
  })
]]):format(script))
t.keys "M-x test.check_then_insert RET"
wait_for(function() return messages() == "quick 8" end, "the first snapshot", function() t.advance(0) end)
t.advance(800)
wait_for(function() return messages() == "quick 10" end, "the edit made during checker discovery")
t.eq(select(2, checked():gsub("first%.lua\n", "")), 2, "one follow-up check for the edit")

t.open(b)
put(1, 16)
t.keys "t"
t.type " slow"
t.keys "ESC"
t.advance(800)
wait_slow()
t.lua [[ ned.lsp.diagnostics.set(ned.buffer.current(), "notes", { { start = 0, message = "a note" } }) ]]
t.lua(([[ ned.lsp.register { name = "fake", modes = { "rust" }, cmd = { %q } }
          ned.lsp.enable(true) ]]):format(t.lsp.server()))
wait_for(function() return t.lua "return ned.lsp.server(ned.buffer.current()) ~= nil" end, "the attachment")
wait_stopped()
local left = messages()
t.ok(left:find("a note", 1, true) and not left:find("quick", 1, true) and not left:find("slow", 1, true),
  "the script's diagnostic stays, the checkers' went: " .. left)
t.ok(not t.screen():find("quick 17", 1, true), "and the checker's left the screen")
