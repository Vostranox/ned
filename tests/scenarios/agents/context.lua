-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term, watch

-- Sending context chooses an agent and pastes the selection, file or diagnostics without submitting.

local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then
  print("agents/context: this build has no terminal engine")
  return
end
local root = t.root()
local program = root .. "/tests/scenarios/agents/agent"
local a = t.file("proj/a.txt", "one\ntwo\nthree\n")
local b = t.file("proj/b.txt", "beta\n")
local dir = a:match("^(.*)/a%.txt$")

local function contents(path)
  local f = assert(io.open(path, "rb"))
  local s = f:read("a")
  f:close()
  return s
end

local function wait_log(path, want)
  for _ = 1, 500 do
    t.settle()
    local got = contents(path)
    if got:find(want, 1, true) then
      return got
    end
    t.proc.run("sleep", "0.02")
  end
  error(("the agent never read %q; it read %q"):format(want, contents(path)))
end

local function start(kind, cwd)
  local log = t.file(kind .. ".log", "")
  t.lua(([[
    ned.spawn(function()
      _G[%q] = ned.agents.start { kind = %q, argv = %s, cwd = %q, project = %q,
                                  placement = "hidden", wait = false }
      _G[%q]:report { state = "idle" }
    end)
  ]]):format(kind, kind, t.source(t.stand_in(program, log)), cwd or dir, dir, kind))
  t.settle()
  local name = t.lua(("return %s:buffer().name"):format(kind))
  t.ok(t.term.wait_screen(name, "Ready.", 10000), "the agent draws its prompt")
  return log
end

local log = start("codex")
local function region(from, to)
  t.lua(([[ ned.window.current():set_selections({ { mark = %d, head = %d } }, { region = "active" }) ]])
    :format(from, to))
end

t.open(a)
region(4, 14)
t.keys "M-x agents.send RET"
t.expect_echo "Sent 2 lines to proj/codex: @a.txt#L2-3"
wait_log(log, "\27[200~@a.txt (lines 2-3) \27[201~")
t.ok(not contents(log):find("\r", 1, true), "context goes without Enter")

t.eq(t.lua [[ return ned.buffer.current() == codex:buffer() ]], true, "ready to type a prompt")
t.type "explain"
wait_log(log, "explain")
t.keys "M-x live.back RET"
t.eq(t.lua [[ return ned.buffer.current().name ]], "a.txt", "back to the selection")

-- A file reference would send stale text.
t.lua [[ ned.buffer.current():insert(0, "X") ]]
region(5, 15)
t.keys "M-x agents.send RET"
t.expect_echo "Sent 2 lines to proj/codex: a.txt:2-3 (unsaved)"
wait_log(log, "explain\27[200~ From a.txt:2-3 (unsaved):")
wait_log(log, "two")
t.keys "RET"

t.open(t.file("proj/big.txt", ""))
t.lua [[ ned.buffer.current():insert(0, string.rep("x", 300 * 1024)) ]]
t.keys "M-x agents.send RET"
t.expect_echo "The unsaved text is too large to send (over 256 KiB): save it, or send a region"

t.open(b)
t.keys "M-x agents.send RET"
t.expect_echo "→ proj/codex: @b.txt"
wait_log(log, "\27[200~@b.txt \27[201~")

t.file("proj/my notes.txt", "n\n")
t.open(dir)
t.lua [[
  local text = ned.buffer.current():text()
  ned.window.current():set_selections({ { head = text:find("a.txt", 1, true) - 1 } })
]]
t.keys "m"
t.lua [[
  local text = ned.buffer.current():text()
  ned.window.current():set_selections({ { head = text:find("my notes.txt", 1, true) - 1 } })
]]
t.keys "m"
t.keys "M-x agents.send RET"
t.expect_echo "→ proj/codex: 2 files"
wait_log(log, '\27[200~@a.txt @"my notes.txt" \27[201~')
t.open(b)

t.lua [[
  ned.option.set("lsp.diagnostics", true)
  ned.lsp.diagnostics.set(ned.buffer.current(), "lint", {
    { start = { line = 1, col = 0 }, ["end"] = { line = 1, col = 4 }, severity = "warning",
      message = "beta is unused", code = "W1" },
  })
]]
t.settle()
t.keys "M-x agents.send_diagnostics RET"
t.expect_echo "→ proj/codex: 1 diagnostic"
wait_log(log, "b.txt:1:1: warning[W1]: beta is unused")
wait_log(log, "Diagnostics (lint):")

t.eq(t.lua [[ return ned.buffer.current() == codex:buffer() ]], true, "diagnostics focus the agent")
t.keys "M-x live.back RET"

-- A blocked agent's dialog would receive the paste.
t.open(b)
t.lua [[ ned.spawn(function() codex:report { state = "blocked", reason = "Bash rm -rf build" } end) ]]
t.settle()
t.keys "M-x agents.send RET"
t.expect_echo "proj/codex is blocked: answer it first"
t.eq(t.lua [[ return ned.buffer.current().name ]], "b.txt", "a refused send keeps focus")
t.lua [[ ned.spawn(function() codex:report { state = "idle" } end) ]]
t.settle()

-- A clean buffer with a known disk conflict needs literal text even for an idle agent.
t.keys "M-x file.auto_revert_toggle RET"
region(0, 4)
t.ok(t.ext("watch", "wait_idle"))
t.file(b, "replacement\n")
t.ext("watch", "inject", b, "modified")
t.ok(t.ext("watch", "wait_idle"))
t.advance(450)
t.settle()
t.ok(t.screen():find("changed on disk", 1, true), t.screen())
t.keys "M-x agents.send RET"
wait_log(log, "From b.txt:1 (unsaved):\n```\nbeta\n```\n")
t.keys "M-x live.back RET"
t.lua [[ ned.window.current():set_selections({ { head = 0 } }) ]]
t.keys "M-x agents.send RET"
t.expect_echo "Sent 1 line to proj/codex: b.txt:1 (unsaved)"

t.lua [[ ned.spawn(function() codex:kill() end) ]]
t.settle()
local claude_log = start("claude")
t.open(t.file("proj/c.txt", "one\ntwo\n"))
region(4, 8)
t.keys "M-x agents.send RET"
t.expect_echo "Sent 1 line to proj/claude: @c.txt#L2"
wait_log(claude_log, "\27[200~@c.txt#L2 \27[201~")

t.lua [[
  ned.spawn(function()
    ned.api.call("agent.report_session", { session = claude:id(), native_id = "7a1c-reply" })
    ned.api.call("agent.hook", { agent = "claude", event = "Stop",
      payload = { session_id = "7a1c-reply", last_assistant_message = "All done: the tests pass." } })
  end)
]]
t.settle()
t.open(t.file("proj/notes.txt", ""))
t.keys "M-x agents.insert_reply RET"
t.eq(t.buffer("notes.txt"), "All done: the tests pass.")
t.lua [[ ned.spawn(function() claude:kill() end) ]]
for _ = 1, 250 do
  t.settle()
  if t.lua [[ return #ned.agents.list() ]] == 0 then
    break
  end
  t.proc.run("sleep", "0.02")
end

local x = t.file("proj/sub/x.txt", "x\n")
local gemini_log = start("gemini", x:match("^(.*)/x%.txt$"))
t.open(x)
t.keys "M-x agents.send RET"
t.expect_echo "→ proj/gemini: @x.txt"
wait_log(gemini_log, "\27[200~@x.txt \27[201~")
t.lua [[ ned.spawn(function() gemini:kill() end) ]]
t.settle()

local fresh = t.file("proj/selected.txt", "one\ntwo\nthree\n")
local copilot_log = start("copilot")
t.lua(([[ ned.spawn(function()
  outside = ned.agents.external {kind="claude", native_id="context-outside", project=%q}
  outside:report {state="idle", source="registry"}
end) ]]):format(dir))
t.open(fresh)
t.keys "M-x agents.send RET"
wait_log(copilot_log, "@selected.txt ")
local second_log = start("codex")
local other = t.file("other/foreign.txt", "outside the agents' project\n")
t.open(other)
t.keys "M-x agents.send RET"
t.settle()
t.ok(t.lua [[ return ned.picker.session() ~= nil ]], "ambiguous send opened a picker")
t.ok(not t.screen():find("outside ned",1,true), "the disconnected external Claude cannot receive")
t.type "copilot"
t.keys "RET"
t.settle()
wait_log(copilot_log, "foreign.txt")
t.open(t.file("third/visible.txt","visible choice\n"))
t.lua [[ editor=ned.window.current(); beside=editor:split("below"); beside:set_buffer(codex:buffer()) ]]
t.settle()
t.eq(t.lua [[ return ned.window.current()==editor ]],true)
t.keys "M-x agents.send RET"
wait_log(second_log, "visible.txt")
t.eq(t.lua [[ return ned.window.current() == beside ]], true, "reuse the visible agent window")
t.lua [[ beside:close() ]]
t.open(fresh)
t.lua [[ edit = ned.window.current(); previous = edit.buffer; edit:set_buffer(codex:buffer()) ]]
t.settle()
t.lua [[ edit:set_buffer(previous) ]]
t.settle()
t.keys "M-x agents.send RET"
wait_log(second_log, "@selected.txt ")
t.eq(t.lua [[ return ned.buffer.current() == codex:buffer() ]], true)
t.keys "M-x agents.send_target RET"
t.type "copilot"
t.keys "RET"
t.settle()
t.expect_echo "Send target: proj/copilot"
local function report_dir(cwd)
  t.lua(([[
    moved = nil
    ned.spawn(function()
      moved = ned.api.call("agent.report_session", { session = copilot:id(), native_id = "moving", cwd = %q })
    end)
  ]]):format(cwd))
  t.settle()
  t.eq(t.lua [[ return moved and moved.native_id ]], "moving")
end
report_dir(dir .. "/sub")
t.open(x)
t.lua [[ copilot:report {state="working"} ]]
t.keys "M-x agents.send RET"
t.ok(t.screen():find("Queue context", 1, true), t.screen())
t.lua [[ saved_name = copilot:name(); copilot:rename("recipient") ]]
t.settle()
t.ok(t.screen():find("recipient is working. Queue context", 1, true), t.screen())
t.keys "y"
t.lua [[ copilot:rename(saved_name) ]]
t.settle()
t.eq(t.lua [[ return ned.buffer.current() == copilot:buffer() ]], true, "queued context focuses its recipient")
t.ok(not contents(copilot_log):find("x.txt ", 1, true), "nothing was pasted into a running turn")
-- The queued name must still refer to sub/x.txt after the agent moves back up.
report_dir(dir)
t.lua [[ copilot:report {state="idle"} ]]
local sent = wait_log(copilot_log, "x.txt "):gsub("\\", "/")
t.ok(sent:find("@sub/x.txt ", 1, true), sent)

-- Work in progress can move the original lines before the queued context goes out.
t.open(t.file("proj/queued.txt", "one\ntwo\nthree\n"))
region(4, 8)
t.lua [[ copilot:report {state="working"} ]]
t.keys "M-x agents.send RET y"
t.keys "M-x live.back RET"
t.eq(t.lua [[ return ned.buffer.current().name ]], "queued.txt")
t.lua [[ ned.buffer.current():insert(0, "header\n") ]]
t.keys "M-x file.save RET"
t.settle()
t.lua [[ copilot:report {state="idle"} ]]
wait_log(copilot_log, "From queued.txt:2:\n```\ntwo\n```\n")

t.open(fresh)
region(4, 14)
t.keys "M-x live.side_focus RET"
t.keys "/"
t.type "codex"
t.keys "RET"
t.settle()
t.keys "1 <backspace> s"
t.settle()
wait_log(second_log, "@selected.txt (lines 2-3)")
t.keys "M-x live.back RET"
t.eq(t.lua [[ return ned.buffer.current().name ]], "selected.txt", "return to the edit behind this preview")
t.eq(t.lua [[ return ned.window.current():selections()[1].head ]], 14)

-- A selection made after visiting a terminal supersedes the saved file selection.
t.keys "M-x live.side_focus RET RET"
t.eq(t.lua [[ return ned.buffer.current() == codex:buffer() ]], true)
t.keys "M-x terminal.copy_mode RET"
local sender = t.lua [[ return ned.buffer.current().name ]]
local ready = t.lua [[ return ned.buffer.current():text():find("Ready.", 1, true) ]]
region(ready - 1, ready - 1 + #"Ready.")
t.keys "M-x live.side_focus RET / C-<backspace>"
t.type "copilot"
t.keys "RET s"
wait_log(copilot_log, "From terminal " .. sender .. ":\n```\nReady.\n```\n")

-- A finished command keeps its output in copy mode, with the same file behind the visit.
t.keys "M-x live.back RET"
t.eq(t.lua [[ return ned.buffer.current().name ]], "selected.txt")
local finished = t.lua(([[
  return ned.terminal.open { name = "buildresult", cmd = %s, placement = "hidden" }:buffer().name
]]):format(t.source(t.script("echo error-detail", "echo error-detail"))))
t.ok(t.term.wait_exit(finished, 10000))
t.keys "M-x live.side_focus RET / C-<backspace>"
t.type "buildresult"
t.keys "RET RET"
t.eq(t.lua [[ return ned.buffer.current().name ]], finished)
local error_at = t.lua [[ return ned.buffer.current():text():find("error-detail", 1, true) ]]
region(error_at - 1, error_at - 1 + #"error-detail")
t.keys "M-x live.side_focus RET / C-<backspace>"
t.type "copilot"
t.keys "RET s"
wait_log(copilot_log, "From terminal " .. finished .. ":\n```\nerror-detail\n```\n")
t.lua [[ ned.spawn(function() copilot:kill(); codex:kill() end) ]]
t.settle()
