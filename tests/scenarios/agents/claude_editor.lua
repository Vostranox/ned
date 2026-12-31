-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: api, term

-- A prefix argument submits the edited prompt only after Claude reads it.

local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then
  print("agents/claude_editor: this build has no terminal engine")
  return
end
local server = t.api.start()
t.ok(server.cli, "the thin client exists (cargo build -p ned)")
local root = t.root()
local program = root .. "/tests/scenarios/agents/agent"
local a = t.file("proj/a.txt", "one\ntwo\n")
local dir = a:match("^(.*)/a%.txt$")
local log = t.file("claude.log", "")

local function contents()
  local f = assert(io.open(log, "rb"))
  local s = f:read("a")
  f:close()
  return s
end

local function wait_for(ready, what)
  for _ = 1, 750 do
    t.settle()
    local got = ready()
    if got then
      return got
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s; the agent read %q\n%s"):format(what, contents(), t.buffer("Messages") or ""))
end

t.lua(([[
  ned.spawn(function()
    claude = ned.agents.start { kind = "claude", argv = %s, cwd = %q, project = %q,
                                placement = "hidden", wait = false }
    claude:report { state = "idle" }
  end)
]]):format(t.source(t.stand_in(program, log)), dir, dir))
t.settle()
t.ok(t.term.wait_screen(t.lua "return claude:buffer().name", "Ready.", 10000), "the agent draws its prompt")

t.open(a)
t.lua [[ ned.window.current():set_selections({ { mark = 4, head = 8 } }, { region = "active" }) ]]
t.keys "M-x agents.ask RET"
-- The edit session can replace the echo before the assertion runs.
local opens = "→ proj/claude: its prompt opens here (C-c C-c finishes it)"
t.ok(t.buffer("Messages"):find(opens, 1, true), "the echo area said where the prompt opens")
local function prompt_buffer(after)
  return wait_for(function()
    local name = t.lua [[
      for _, b in ipairs(ned.buffer.list()) do
        if b.name:find("agent-prompt-", 1, true) == 1 then return b.name end
      end
    ]]
    local text = name and t.buffer(name)
    return text and after(text) and name
  end, "Claude's prompt in an edit session")
end

local function edit_prompt(name, text)
  t.lua(([[
    local b = ned.buffer.get(%q)
    for _, v in ipairs(ned.view.list()) do
      if v.buffer == b then v:select() return end
    end
    ned.view.current():set_buffer(b)
  ]]):format(name))
  t.lua(([[ local b = ned.buffer.get(%q) b:insert(#b:text(), %q) ]]):format(name, text))
end

local function wait_for_enter(text, what, start)
  wait_for(function()
    local bytes = contents()
    local _, last = bytes:find(text .. "\n", start or 1, true)
    return last and bytes:find("\r", last + 1, true)
  end, what)
end

local prompt = prompt_buffer(function(text) return text:find("> two", 1, true) end)
t.ok(contents():find("\7", 1, true), "Claude was sent C-g")
edit_prompt(prompt, "explain this")
t.keys "C-c C-c"
local edited = wait_for(function()
  return contents():find("EDITED:> two\n\nexplain this", 1, true)
end, "Claude takes the finished prompt")
t.ok(t.term.wait_screen(t.lua "return claude:buffer().name", "explain this", 10000), "Claude shows the prompt")
for _ = 1, 10 do
  t.advance(100)
end
t.ok(not contents():find("\r", edited, true), "a plain C-c C-c leaves the prompt in Claude's input")
t.eq(t.lua [[ return ned.buffer.current() == claude:buffer() ]], true, "continue typing in Claude")

t.keys "M-x live.back RET"
t.keys "M-x agents.ask RET"
local again = prompt_buffer(function() return true end)
local asked = contents():find("\7", edited, true)
t.ok(not contents():sub(edited, asked):find("\r", 1, true), "no Enter before Claude was asked again")
edit_prompt(again, "go on")
t.keys "C-/ C-c C-c"
wait_for_enter("go on", "Enter after Claude read the prompt finished with C-/ C-c C-c")

t.keys "M-x live.back RET"
t.keys "M-x agents.ask RET"
local third = prompt_buffer(function() return true end)
edit_prompt(third, "from the first frame")
t.lua [[ finishing = ned.window.current(); origin_frame = ned.frame.current() ]]
t.keys "M-x frame.new RET"
t.open(t.file("other.txt", "unrelated edit"))
t.lua [[
  other_edit = ned.window.current()
  other_file = other_edit.buffer
  assert(ned.frame.current() ~= origin_frame)
  ned.spawn(function() ned.command.run("edit_session.finish", {}, { view = finishing, prefix = 4 }) end)
]]
wait_for_enter("from the first frame", "Enter after Claude read the prompt finished from the other frame")
t.ok(t.lua [[ return ned.window.current() == other_edit and other_edit.buffer == other_file ]],
  "finishing the prompt leaves the other frame alone")
t.ext("pointer", "focus", t.lua("return ned.frame.current().id"), false)
t.ext("pointer", "focus", t.lua("return origin_frame.id"), true)
t.eq(t.lua [[ return ned.buffer.current() == claude:buffer() ]], true, "submitting focuses Claude in its own frame")
t.keys "M-x live.back RET"
t.eq(t.lua [[ return ned.buffer.current().name ]], "a.txt", "Back returns to the original edit")

local old = "Please check the old result and report back"
local new = "Please check the new result and report back"
t.keys "M-x agents.ask RET"
edit_prompt(prompt_buffer(function() return true end), old)
t.keys "C-c C-c"
t.ok(t.term.wait_screen(t.lua "return claude:buffer().name", old, 10000), "Claude shows the original input")
t.keys "M-x live.back RET"
t.keys "M-x agents.ask RET"
edit_prompt(prompt_buffer(function() return true end), new)
t.keys "C-/ C-c C-c"
wait_for_enter(new, "Enter after editing only the middle of the prompt")
t.keys "M-x live.back RET"

local start = #contents() + 1
t.keys "M-x agents.ask RET"
edit_prompt(prompt_buffer(function() return true end), new)
t.keys "C-/ C-c C-c"
wait_for_enter(new, "Enter after finishing the same prompt unchanged", start)
t.keys "M-x live.back RET"

-- The editor may exit before Claude takes the file. Never send Enter to the old input.
t.file("claude.log.hide", "")
t.keys "M-x agents.ask RET"
local unseen = prompt_buffer(function(text) return text:find("> two", 1, true) end)
edit_prompt(unseen, "not visible yet")
t.keys "C-/ C-c C-c"
local read = wait_for(function()
  return contents():find("EDITED:> two\n\nnot visible yet", 1, true)
end, "the editor returned")
wait_for(function()
  t.advance(100)
  return (t.buffer("Messages") or ""):find("The prompt was not submitted", 1, true)
end, "the unconfirmed prompt times out")
t.ok(not contents():find("\r", read, true), "no Enter when the edited prompt did not appear")
t.lua [[ ned.spawn(function() claude:kill() end) ]]
t.settle()
