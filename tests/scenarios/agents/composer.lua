-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: term

-- Agent sessions keep separate drafts but share prompt history by kind.

local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then
  print("agents/composer: this build has no terminal engine")
  return
end
local root = t.root()
local program = root .. "/tests/scenarios/agents/agent"
local a = t.file("proj/a.txt", "one\ntwo\n")
t.file("proj/src/lib.rs", "fn main() {}\n")
local dir = a:match("^(.*)/a%.txt$")
local log = t.file("codex.log", "")

local function contents()
  local f = assert(io.open(log, "rb"))
  local s = f:read("a")
  f:close()
  return s
end

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.advance(50)
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s; the agent read %q"):format(what, contents()))
end

local function wait_log(want)
  wait_for(function() return contents():find(want, 1, true) end, ("%q in the agent log"):format(want))
end

local function send_prompt(text)
  t.keys "C-c C-c"
  wait_log("\27[200~" .. text .. "\27[201~\r")
  -- The terminal can read the paste before composer.send resumes to close the draft and switch windows.
  wait_for(function() return t.lua [[ return ned.buffer.get("prompt: proj/codex") == nil ]] end,
    "the sent composer to close")
  t.expect_echo "→ proj/codex: prompt sent"
end

t.lua(([[
  ned.spawn(function()
    codex = ned.agents.start { kind = "codex", argv = %s, cwd = %q, project = %q,
                               placement = "hidden", wait = false }
    codex:report { state = "idle" }
  end)
]]):format(t.source(t.stand_in(program, log)), dir, dir))
t.settle()
t.ok(t.term.wait_screen(t.lua "return codex:buffer().name", "Ready.", 10000), "the agent draws its prompt")

t.open(a)
t.lua [[ ned.window.current():set_selections({ { mark = 0, head = 4 } }, { region = "active" }) ]]
t.keys "M-x agents.ask RET"
t.eq(t.lua [[ return ned.buffer.current().name ]], "prompt: proj/codex", "the composer is selected")
t.expect_echo(nil)
t.eq(t.buffer("prompt: proj/codex"), "> one\n\n", "the region quoted")
t.type "why?"
send_prompt("> one\n\nwhy?")

t.eq(t.lua [[ return ned.buffer.current() == codex:buffer() ]], true, "the agent has focus after send")
t.keys "M-x live.back RET"

t.lua [[ ned.window.current():set_selections({ { head = 0 } }) ]]
t.keys "M-x agents.ask RET"
t.eq(t.buffer("prompt: proj/codex"), "")
t.type "my draft"
t.keys "M-p"
t.eq(t.buffer("prompt: proj/codex"), "> one\n\nwhy?")
t.keys "M-x buffer.kill_current RET s"
t.expect_echo "Go back to your draft before saving"
t.eq(t.lua [[ return ned.keymap.lookup("M-N").cmd ]], "compile.project", "shifted in the composer")
t.keys "M-n"
t.eq(t.buffer("prompt: proj/codex"), "my draft", "past the newest prompt: the user's own text again")
t.scheme "emacs"
t.keys "M-p"
t.eq(t.buffer("prompt: proj/codex"), "> one\n\nwhy?")
t.keys "M-n"
t.eq(t.buffer("prompt: proj/codex"), "my draft")
t.scheme "ned-adv360"

-- The filename prompt stays open while the user browses history in the main window.
t.keys "M-x window.delete_others RET"
t.keys "M-x buffer.kill_current RET s"
t.ok(t.screen():find("Write file", 1, true), t.screen())
t.keys "C-d M-p"
t.eq(t.buffer("prompt: proj/codex"), "> one\n\nwhy?")
t.keys "C-d"
t.type "draft.txt"
t.keys "RET"
t.expect_echo "Go back to your draft before saving"
t.ok(not io.open(dir .. "/draft.txt", "rb"), "the recalled prompt was not written")
t.keys "M-x composer.next RET"
t.eq(t.buffer("prompt: proj/codex"), "my draft")
t.keys "C-c C-k"
t.expect_echo "Prompt discarded"

-- An edited recall that matches the draft should save once.
t.keys "M-x agents.ask RET"
t.lua [[
  composer = ned.buffer.current()
  composer:insert(0, "> one\n\nwhy")
]]
t.keys "M-p <backspace>"
t.eq(t.buffer("prompt: proj/codex"), "> one\n\nwhy")
t.keys "M-x composer.next RET"
t.keys "M-x buffer.kill_current RET s"
t.ok(t.screen():find("Write file", 1, true), t.screen())
t.type "draft.txt"
t.keys "RET"
local saved = assert(io.open(dir .. "/draft.txt", "rb"))
t.eq((saved:read("a"):gsub("\r\n", "\n")), "> one\n\nwhy\n")
saved:close()
t.ok(t.lua [[ return ned.buffer.get(composer) == nil ]], "saving closed the composer")

t.open(a)
t.lua [[ ned.window.current():set_selections({ 0 }) ]]
t.keys "M-x agents.ask RET"
t.type "    indented"
send_prompt("    indented")
t.keys "M-x live.back RET"

t.lua [[
  ned.tab.new { name = "agent", buffer = codex:buffer() }
  agent_window = ned.window.current()
  ned.tab.new { name = "build" }
  build_window = ned.window.current()
  ned.compile.run { command = "echo build-result" }
]]
wait_for(function() return (t.buffer("compile") or ""):find("\nCompilation finished", 1, true) end,
  "the compilation to finish")
t.lua [[
  local popup = ned.window.current()
  assert(popup.role == "popup" and popup.buffer.name == "compile")
  output = popup.buffer
  local at = assert(output:text():find("\nbuild-result", 1, true))
  popup:set_selections({ { mark = at, head = at + #"build-result" } }, { region = "active" })
]]
t.keys "M-x agents.ask RET"
t.eq(t.buffer("prompt: proj/codex"), "> build-result\n\n", "the composer quotes the popup selection")
t.ok(t.screen():find("> build-result", 1, true), t.screen())
t.type "explain the build"
send_prompt("> build-result\n\nexplain the build")
t.ok(t.lua [[ return ned.window.current() == agent_window and agent_window.buffer == codex:buffer() ]],
  "sending from the popup focuses the existing agent window in its tab")
t.ok(not t.screen():find("Back", 1, true), t.screen())
t.keys "y"
wait_log("explain the build\27[201~\ry")
t.keys "M-x live.back RET"
t.ok(t.lua [[
  local w = ned.window.current()
  local s = w:selections()[1]
  return w == build_window and w.buffer == output and s.mark ~= nil
    and output:text():sub(s.mark + 1, s.head) == "build-result"
]], "Back restores the selected build result in the surviving window of the build tab")
t.ok(t.screen():find("build-result", 1, true), t.screen())
t.lua [[ ned.tab.select(1) ]]

t.keys "M-x agents.ask RET"
t.type "look at "
t.keys "@"
wait_for(function() return (t.buffer("Minibuf-1") or ""):find("^Mention file: ") end, "the file prompt")
t.type "src/lib.rs"
t.keys "RET"
t.eq(t.buffer("prompt: proj/codex"), "look at @src/lib.rs ")
t.keys "C-c C-c"
wait_for(function() return (t.echo() or ""):find("has unsent text in its input", 1, true) end,
  "the warning about the text typed in the terminal")
t.eq(t.buffer("prompt: proj/codex"), "look at @src/lib.rs ")
t.ok(not contents():find("look at", 1, true), "the terminal draft stayed separate")

t.lua(([[
  ned.spawn(function()
    other = ned.agents.start { kind = "codex", argv = { "sleep", "600" }, cwd = %q, project = %q,
                               placement = "hidden", wait = false }
    other:report { state = "working" }
  end)
]]):format(dir, dir))
t.settle()
t.keys "M-x agents.select RET"
t.type "working"
t.keys "RET"
t.keys "M-x agents.ask RET"
local second = t.lua [[ return ned.buffer.current().name ]]
t.ok(second ~= "prompt: proj/codex", "its own composer: " .. second)
t.type "for the other"
t.keys "M-x agents.ask RET"
t.eq(t.lua [[ return ned.buffer.current().name ]], second, "found again, not made anew")
t.eq(t.buffer(second), "for the other", "with its draft")
t.eq(t.buffer("prompt: proj/codex"), "look at @src/lib.rs ", "the first session's draft waits")
t.keys "C-c C-k"
t.lua [[ ned.spawn(function() codex:kill() other:kill() end) ]]
t.settle()
