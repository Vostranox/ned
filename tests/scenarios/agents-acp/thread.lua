-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: api, proc

-- An ACP agent's thread under the user's scheme, with the fake agent `ned-test-acp`: `agents.new_here` asks
-- for the folder and opens the thread ready to type in; `C-c C-c` sends the prompt; the thread says what runs
-- and how to stop it; a second prompt waits; a permission question lists the agent's options with the keys
-- that pick them in the thread; the turn's end leaves the prompt alone.

local t = ned.test
t.scheme "ned-adv360"
local server = t.api.start()
local program = t.exe(server.cli:match("^(.*)/[^/]+$") .. "/ned-test-acp")
t.open(t.file("proj/a.txt", "one\ntwo\n"))
t.eq(t.lua [[ return ned.keymap.lookup("M-n").cmd ]], "compile.project", "in a file")
t.lua(([[
  ned.opt.agents.default = "codex"
  ned.opt.agents.use_acp = { "codex" }
  ned.opt.agents.choose = false
  ned.opt.agents.acp_adapters = { codex = { command = %q, label = "Codex" } }
]]):format(program))

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.advance(20)
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s:\n%s"):format(what, t.screen()))
end

local function thread()
  return t.buffer("proj/codex") or ""
end

local function state()
  return t.lua [[ local a = ned.agents.get("proj/codex"); return a and a:state() ]]
end

local function shows(text)
  wait_for(function() return thread():find(text, 1, true) end, ("%q in the thread"):format(text))
end

t.keys "M-x agents.new_here RET"
wait_for(function() return t.screen():find("Let Codex and other ACP agents", 1, true) end, "the question")
t.keys "SPC y"
t.settle()
t.ok(t.screen():find("Let Codex and other ACP agents", 1, true), "typing did not grant trust")
t.advance(500)
t.keys "M-y"
wait_for(function() return state() == "idle" end, "ready")
t.eq(t.lua "return ned.buffer.current().name", "proj/codex", "the thread is selected")
t.eq(thread(), "\n")

-- A primary cursor in the transcript must not discard the rest of the selection.
t.type "αx βy"
t.lua [[ local v = ned.view.current()
         v:set_selections({ 0, v.buffer:len() }, { primary = 1 }) ]]
t.keys "@"
t.expect_echo "Select text within the prompt"
t.eq(t.lua "return #ned.view.current():selections()", 2)
t.lua [[ local v = ned.view.current()
         v:set_selections({ { mark = v.buffer:len(), head = 0 } }, { region = "active" }) ]]
t.keys "@"
t.expect_echo "Select text within the prompt"
t.eq(t.lua "return ned.view.current():selections()[1].head", 0)
t.eq(thread(), "\nαx βy")

-- A single file picker serves both selections, even when one goes backwards.
t.lua [[
  local v = ned.view.current()
  local at = v.buffer:len()
  v:set_selections({
    { mark = at - #"x βy", head = at - #" βy" },
    { mark = at, head = at - 1 },
  }, { region = "active" })
]]
local function mention()
  t.keys "@"
  wait_for(function() return (t.buffer("Minibuf-1") or ""):find("^Mention file: ") end, "the file prompt")
end
mention()
t.type "a.txt"
t.keys "RET"
t.eq(thread(), "\nα@a.txt  β@a.txt ")
mention()
t.keys "C-g"
t.eq(thread(), "\nα@a.txt @ β@a.txt @")
t.eq(t.lua "return #ned.view.current():selections()", 2)
t.lua [[ local v = ned.view.current(); v:set_selections({ v.buffer:len() }) ]]
t.keys "C-c C-k"
t.eq(thread(), "\n")

-- A completion filter can split a command before a multibyte suffix.
-- The second cursor only loses its filter because it is in an argument.
t.type "/mo光 /mo"
t.lua [[ local v = ned.view.current()
         v:set_selections({ v.buffer:len() - #"光 /mo", v.buffer:len() }) ]]
t.keys "C-f"
wait_for(function() return (t.buffer("completion-popup") or ""):find("/model", 1, true) end, "/model")
t.keys "M-SPC e"
t.eq(thread(), "\n/mo e光 /mo e")
t.keys "TAB"
t.eq(thread(), "\n/model /mo")
t.lua [[ local v = ned.view.current(); v:set_selections({ v.buffer:len() }) ]]
t.keys "C-c C-k"
t.eq(thread(), "\n")

-- Ready to type at once, whatever the scheme's states are.
t.type "/script permission"
t.eq(thread():match("[^\n]*$"), "/script permission")
t.keys "C-c C-c"
shows "Codex asks: Edit (t1)"
local options = "\n  C-c C-y  Allow\n  C-c C-a  Always allow\n  C-c C-d  Reject\n  Never allow\n"
t.ok(thread():find(options, 1, true), thread())
t.type "and the tests"
t.keys "C-c C-c"
t.ok(thread():find("\nQueued: and the tests\n$"), thread())

t.advance(500)
t.keys "C-c C-y"
t.expect_messages "→ proj/codex: Allow"
wait_for(function() return not thread():find("Queued:", 1, true) end, "the queued prompt to go out")
wait_for(function() return state() == "done" end, "the reply")
wait_for(function() return not thread():find("is working", 1, true) end, "the end of its turn")
t.ok(thread():find("\n\n$"), thread())

-- The draft and transcript share a buffer. Only the draft gives up Compile.
t.eq(t.lua [[ return ned.keymap.lookup("M-n").cmd ]], "composer.next", "at the empty draft")
t.eq(t.lua [[ return ned.keymap.lookup("M-N").cmd ]], "compile.project", "shifted in the draft")
t.type "my draft"
for _, scheme in ipairs { "emacs", "ned-adv360" } do
  t.scheme(scheme)
  t.eq(t.lua [[ return ned.keymap.lookup("M-n").cmd ]], "composer.next", scheme)
  t.keys "M-p"
  t.eq(thread():match("[^\n]*$"), "and the tests", scheme)
  t.keys "M-n"
  t.eq(thread():match("[^\n]*$"), "my draft", scheme)
end
t.keys "C-c C-k"

-- Enter on an option works in normal state, too.
t.keys "M-x agents.ask RET"
t.type "/script permission-command"
t.eq(thread():match("[^\n]*$"), "/script permission-command")
t.keys "C-c C-c"
shows "Codex asks: Check files  $ cat notes.txt"
t.keys "<up>"
t.lua [[ ned.modal.enter("normal") ]]
t.advance(500)
t.keys "RET"
shows "You chose: Reject"
wait_for(function() return state() == "done" end, "the refusal")

-- An async Codex question stays selectable when the working timer ticks.
t.keys "M-x agents.ask RET"
t.type "/script elicit-async"
t.keys "C-c C-c"
shows "Codex asks: Include examples?"
t.advance(1000)
t.settle()
t.eq(state(), "blocked")
t.ok(not thread():find("Codex is working", 1, true), thread())
t.keys "<up> <up> <up> <down> RET"
shows "Include examples? — No"
shows '"question_0":"No"'
wait_for(function() return state() == "done" end, "the form reply")

-- From the draft, agents.answer visits the first option without answering.
for _, scheme in ipairs { "emacs", "ned-adv360" } do
  t.scheme(scheme)
  t.keys "M-x agents.ask RET"
  local before = #thread()
  t.type "/script permission"
  t.keys "C-c C-c"
  wait_for(function() return thread():find(options, before + 1, true) end, "the new permission options")
  t.advance(500)
  t.keys "M-x agents.answer RET"
  t.settle()
  t.ok(t.lua "return ned.picker.session() == nil", scheme)
  t.eq(state(), "blocked", scheme)
  local head = t.lua "return ned.view.current():selections()[1].head"
  t.eq(thread():sub(head + 1):match("[^\n]*"), "  C-c C-y  Allow", scheme)
  t.advance(500)
  t.keys "RET"
  wait_for(function() return state() == "done" end, "the reply")
  t.ok(thread():find("You chose: Allow\n", before + 1, true), thread())
end

t.lua [[ ned.view.current():set_selections({ 0 }) ]]
t.eq(t.lua [[ return ned.keymap.lookup("M-n").cmd ]], "compile.project", "in the transcript")

-- `agents.ask` leads to the prompt; stopping a turn says so.
t.keys "M-x agents.ask RET"
t.eq(t.lua "return ned.buffer.current().name", "proj/codex")
t.type "/script cancel-ok"
t.keys "C-c C-c"
shows "\n  working\n"
t.advance(1000)
shows "Codex is working (C-c C-k to stop with an empty prompt)"
t.lua [[
  sending = ned.spawn(function() ned.agents.get("proj/codex"):prompt("withdraw", { wait = true }) end)
]]
shows "Queued: withdraw"
t.lua [[ sending:cancel() ]]
wait_for(function() return not thread():find("Queued:", 1, true) end, "the prompt to be withdrawn")
t.ok(thread():find("Codex is working (", 1, true), thread())
t.lua [[ ned.modal.enter("normal") ]]
t.keys "C-c C-k"
wait_for(function() return thread():find("\n\n$") end, "the turn to stop")

-- Copying the example for a typed letter must still send its text to the draft.
t.scheme "emacs"
t.lua [[
  ned.popup.match { mode = "help-page", select = false }
  ned.view.current():set_selections({ 0 })
]]
t.keys "C-h k x"
t.settle()
local page = t.buffer "Help" or ""
local line = page:match "\n  (ned%.keys%.set[^\n]+)\n"
t.ok(line and line:find('"on-agent-transcript", "<remap> <edit.self_insert>"', 1, true), page)
t.lua(line)
t.keys "x"
t.settle()
t.eq(thread():match("[^\n]*$"), "x")
t.lua [[ ned.spawn(function() ned.agents.get("proj/codex"):kill() end) ]]
wait_for(function() return thread():find("Codex ended.", 1, true) end, "the end")
