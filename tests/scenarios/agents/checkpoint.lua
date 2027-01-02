-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: git, proc

-- Review changes since the last finished review, the first checkpoint or one chosen by hand.

local t = ned.test
t.scheme "ned-adv360"
local dir = t.git.fixture("demo")

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    local got = ready()
    if got then
      return got
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s"):format(what, t.buffer("Messages") or ""))
end

local function review_buffer()
  return t.lua [[
    for _, b in ipairs(ned.buffer.list()) do
      if b.name:find("review: ", 1, true) == 1 then return b.name end
    end
  ]]
end

t.lua(([[
  ned.spawn(function()
    codex = ned.agents.start { kind = "codex", argv = { "sleep", "600" }, cwd = %q, project = %q,
                               placement = "window", wait = false }
    codex:report { state = "idle" }
  end)
]]):format(dir, dir))
t.settle()

t.keys "M-x agents.review RET"
t.expect_echo "demo/codex has no checkpoint yet"

-- Quit after Git creates the ref but before the editor receives the result.
-- A batch file cannot stand in for Git on Windows: it takes no line breaks.
if t.windows then
  t.keys "M-x checkpoint.create RET RET"
  wait_for(function() return t.lua "return codex:info().checkpoints == 1" end, "the first checkpoint")
else
  local publish = t.file("checkpoint-published", [[
case " $* " in
  *" update-ref "*"refs/ned/checkpoints/"*)
    : > "$0.entered"
    while test -f "$0.hold"; do sleep 0.05; done ;;
esac
]])
  local original_git = t.lua "return ned.opt.git.program"
  t.lua(("ned.opt.git.program = %q"):format(t.proc.script(publish, "after_git")))
  t.file(publish .. ".hold", "")
  t.keys "M-x checkpoint.create RET RET"
  wait_for(function()
    local f = io.open(publish .. ".entered")
    if f then f:close() return true end
  end, "Git to publish the first checkpoint")
  t.advance(500)
  t.keys "C-g"
  assert(os.remove(publish .. ".hold"))
  wait_for(function() return t.lua "return codex:info().checkpoints == 1" end, "registration after quit")
  t.lua(("ned.opt.git.program = %q"):format(original_git))
end

t.keys "M-x checkpoint.create RET"
t.ok(t.screen():find("Checkpoint label %(default manual %d%d:%d%d%)"), "the label is asked:\n" .. t.screen())
t.keys "RET"
wait_for(function()
  return (t.buffer("Messages") or ""):find("Checkpoint demo/codex #1 taken", 1, true)
end, "the unchanged tree to reuse the first checkpoint")
wait_for(function()
  return (t.echo() or ""):find("^Checkpoint demo/codex #1 taken: manual %d%d:%d%d$")
end, "the message in the echo area")

local readme = assert(io.open(dir .. "/README.md", "ab"))
readme:write("a line the agent wrote\n")
readme:close()

t.keys "M-x agents.review RET"
local review = wait_for(review_buffer, "the review buffer")
t.ok(wait_for(function()
  local text = t.buffer(review)
  return text and text:find("a line the agent wrote", 1, true)
end, "the agent's change in the review"))
t.lua [[ codex:rename("inspector") ]]
t.settle()
local updated = t.lua [[ return ned.buffer.current():text() ]]
t.ok(updated:find("Review  inspector", 1, true) and not updated:find("demo/codex", 1, true), updated)

t.keys "M-a"
t.settle()
t.lua [[
  local b = ned.buffer.current()
  local _, last = assert(b:text():find("+a line the agent wrote", 1, true))
  b:insert(last, " twice")
]]
t.settle()
t.lua [[ codex:rename("") ]]
t.settle()
t.ok(t.buffer(review):find("+a line the agent wrote twice\n", 1, true), "the edit stays")
t.keys "C-x k RET"
t.settle()
t.ok(t.screen():find("Discard 1 unwritten edit in " .. review .. "?", 1, true), t.screen())
t.keys "n"
t.settle()
t.ok(t.buffer(review):find("+a line the agent wrote twice\n", 1, true), "the edit survives a refused kill")
t.lua [[ ned.buffer.current():undo() ]]
t.ok(t.buffer(review):find("+a line the agent wrote\n", 1, true), "undo restores the line")
t.keys "M-a"
t.settle()
local later = assert(io.open(dir .. "/later.txt", "wb"))
later:write("not yet reviewed\n")
later:close()
t.keys "C-c C-c"
wait_for(function()
  return (t.buffer("Messages") or ""):find("Refresh the review first", 1, true)
end, "the stale review to stay open")
t.eq(t.lua [[ return codex:info().checkpoints ]], 1)
t.keys "g"
wait_for(function() return t.buffer(review):find("not yet reviewed", 1, true) end, "the new change")
t.keys "C-c C-c"
wait_for(function() return t.buffer(review) == nil end, "the reviewed checkpoint")

-- Git cannot take a NUL in the label.
readme = assert(io.open(dir .. "/README.md", "ab"))
readme:write("a second change\n")
readme:close()
t.lua [[
  ned.spawn(function()
    ned.api.call("agent.report_session", { session = codex:id(), native_id = "turns" })
    captured = pcall(ned.api.call, "agent.hook", {
      agent = "codex", event = "UserPromptSubmit", payload = { session_id = "turns", prompt = "bad\0label" },
    })
  end)
]]
wait_for(function() return t.lua "return captured ~= nil" end, "the failed checkpoint")
t.eq(t.lua "return captured", false)
t.keys "M-x agents.review RET"
review = wait_for(review_buffer, "the review after a failed capture")
wait_for(function()
  local text = t.buffer(review)
  return text and text:find("a second change", 1, true) and text:find('"reviewed"', 1, true)
end, "changes since the finished review")
t.keys "M-x review.abort RET"
wait_for(function() return review_buffer() == nil end, "the review to close")
t.lua [[ ned.opt.prompt.layout = "list" ]]

t.keys "M-x checkpoint.list RET"
-- Earlier keystrokes would go to the terminal.
wait_for(function() return t.lua "return ned.picker.session() ~= nil" end, "the checkpoint picker")
wait_for(function()
  return (t.buffer("completions") or ""):find("demo/codex #2  reviewed", 1, true)
end, "the reviewed checkpoint under the agent's display name")
t.type "#1  manual"
t.keys "RET"
review = wait_for(review_buffer, "the review of the picked checkpoint")
t.ok(wait_for(function()
  local text = t.buffer(review)
  return text and text:find("a line the agent wrote", 1, true)
end, "the change since it"))
t.keys "C-c C-k"
wait_for(function() return t.buffer(review) == nil end, "closing the review")

-- A turn in a linked checkout belongs in the same session's picker.
t.resize(200, 24)
local linked = dir .. "-side"
local added = t.git.git(dir, "worktree", "add", "-q", "--detach", linked)
t.eq(added.code, 0, added.stderr)
t.lua(([[
  ned.spawn(function()
    ned.api.call("agent.hook", {
      agent = "codex", event = "UserPromptSubmit",
      payload = { session_id = "turns", cwd = %q, prompt = "linked turn" },
    })
    ned.command.run("agents.review", {}, { prefix = 4 })
  end)
]]):format(linked))
wait_for(function()
  local rows = t.buffer("completions") or ""
  return rows:find("linked turn", 1, true) and rows:find("#1  manual", 1, true)
end, "turns from both worktrees")
readme = assert(io.open(linked .. "/README.md", "ab"))
readme:write("only in the linked checkout\n")
readme:close()
t.type "linked turn"
t.keys "RET"
review = wait_for(review_buffer, "the linked review")
wait_for(function()
  return (t.buffer(review) or ""):find("only in the linked checkout", 1, true)
end, "the change in the linked checkout")

t.keys "M-x review.abort RET"
wait_for(function() return t.buffer(review) == nil end, "the review to close")

t.lua [[ ned.spawn(function() codex:kill() end) ]]
wait_for(function() return t.lua "return #ned.agents.list() == 0" end, "the agent to exit")

-- The project is below the Git root. Both worktrees have the same agent's #1 with the same label.
local linked = dir:gsub("\\", "/"):match("^(.*)/") .. "/linked"
t.git.fixture_step(dir, "worktree", "add", "-q", "--detach", "../linked")
t.file(dir .. "/src/.project", "")
t.open(dir .. "/src/lib.rs")
t.inline_prompts()
t.lua(([[
  ned.keymap.set("global", "<f6>", { cmd = "agents.review", prefix = 4 })
  nested = ned.agents.external { kind = "codex", native_id = "nested", project = %q }
  ned.spawn(function()
    ned.checkpoint.create { path = %q, session = nested, label = "start" }
    ned.checkpoint.create { path = %q, session = nested, label = "start" }
  end)
]]):format(dir .. "/src", dir, linked))
wait_for(function() return t.lua "return nested:info().checkpoints == 2" end, "both checkpoints")
t.ok(t.git.wait(20000))

-- Count project listings and stop the second read while Git is still silent.
local script = t.file("checkpoint-reads", [[
case " $* " in
  *" for-each-ref "*"refs/ned/checkpoints/demo-"*) printf x >> "$0.reads" ;;
  *" for-each-ref "*"refs/ned/checkpoints/linked-"*)
    if test -f "$0.hold"; then
      : > "$0.entered"
      while test -f "$0.hold"; do sleep 0.05; done
    fi ;;
esac
]])
t.lua(("ned.opt.git.program = %q"):format(t.proc.script(script, "before_git")))
t.file(script .. ".hold", "")
t.keys "<f6>"
wait_for(function()
  local f = io.open(script .. ".entered")
  if f then f:close() return true end
end, "the linked worktree read")
t.advance(500)
t.keys "C-g"
local stopped = t.git.wait(5000)
assert(os.remove(script .. ".hold"))
t.ok(stopped, "quit stops the worktree read")
t.settle()
t.eq(t.lua "return ned.picker.session() == nil", true, "no late picker")

t.keys "<f6>"
local rows = wait_for(function()
  local text = t.lua "local s = ned.picker.session() return s and s.inline"
  if text and text:find("#1  start", 1, true) then return text end
end, "the agent's checkpoints")
local reads = assert(io.open(script .. ".reads", "rb"))
t.eq(reads:read("a"), "xx", "one project listing per invocation")
reads:close()
t.eq(select(2, rows:gsub("#1  start", "")), 2, rows)
t.ok(rows:find("linked/", 1, true), rows)
readme = assert(io.open(linked .. "/README.md", "ab"))
readme:write("only in the linked tree\n")
readme:close()
t.keys "RET"
review = wait_for(review_buffer, "the linked worktree review")
wait_for(function()
  return (t.buffer(review) or ""):find("only in the linked tree", 1, true)
end, "the linked change")
