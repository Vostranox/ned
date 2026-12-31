-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term

-- The management table groups sessions by state. Attention visits only sessions with a buffer.
local t = ned.test
t.scheme "ned-adv360"
local work = t.file("a b/.keep", ""):match("^(.*/)%.keep$")
t.lua(("_G.TMP, _G.work = %q, %q"):format(t.tmp(), work))
t.lua(t.windows and [[ ned.opt.terminal.shell = "powershell" ]] or [[ ned.opt.terminal.shell = "sh" ]])
t.lua [[ ned.option.set("notify.toasts", true) ]]
t.lua [[
  ned.spawn(function()
    local function started(kind, name)
      return ned.agents.start { kind = kind, argv = { "sleep", "600" }, cwd = TMP, project = work .. name,
                                placement = "hidden", wait = false }
    end
    _G.blocked = started("codex", "auth")
    _G.busy = started("claude", "docs")
    _G.ended = started("claude", "review")
    _G.outside = ned.agents.external { kind = "claude", native_id = "4f1c-9a", project = work .. "outside" }
    blocked:report { state = "blocked", reason = "Edit src/auth.rs (permission)" }
    busy:report { state = "working", reason = "Bash cargo test" }
    ended:report { state = "working" }
    ended:report { state = "idle", reason = "Stop" }
    outside:report { state = "idle", source = "registry" }
  end)
]]
t.settle()
t.eq(t.lua [[ return blocked:state() ]], "blocked")
t.eq(t.lua [[ return ended:state() ]], "done", "a turn that ended unseen")
t.eq(t.lua [[ return #ned.agents.list() ]], 4)
t.eq(t.lua [[ return ned.agents.list()[4].surface ]], "external", "outsiders last")
t.expect_messages "auth/codex needs you: Edit src/auth.rs"
t.expect_messages "review/claude finished"

t.lua [[ edit = ned.window.current(); source = edit.buffer ]]
t.keys "M-x agents.list RET"
t.eq(t.lua [[ return ned.buffer.current().name ]], "agents")
t.expect_screen "list"

local can_send_escape = t.term.engine() == "ghostty"
t.keys "c"
if can_send_escape then
  t.expect_echo "auth/codex: cancellation requested"
else
  local blocked_name = t.lua [[ return blocked:buffer().name ]]
  t.expect_echo(blocked_name .. ": key was not delivered")
  t.eq(t.lua [[ return blocked:state() ]], "blocked")
end
t.lua [[ blocked:report { state = "working" } ]]
t.settle()
t.eq(t.lua [[ return blocked:state() ]], "working")
t.ok(not t.buffer("Messages"):find("auth/codex: turn ended", 1, true), "the turn is still running")
t.lua [[ blocked:report { state = "idle" } ]]
t.settle()
t.eq(t.buffer("Messages"):find("auth/codex: turn ended", 1, true) ~= nil, can_send_escape,
     "only a delivered cancellation is confirmed")
t.lua [[ blocked:report { state = "blocked", reason = "Edit src/auth.rs (permission)" } ]]
t.settle()
t.keys ", , , l"
local project = work .. "outside"
if t.windows then
  t.expect_echo("Copied: Set-Location -LiteralPath '" .. project:gsub("/", "\\"):gsub("'", "''")
    .. "'; if ($?) { claude --resume 4f1c-9a }")
else
  t.expect_echo("Copied: cd '" .. project:gsub("'", "'\\''") .. "' && claude --resume 4f1c-9a")
end
t.keys "q"

t.scheme "emacs"
t.keys "M-x agents.list RET"
t.keys "RET"
t.ok(t.lua [[
  for _, w in ipairs(ned.window.list()) do
    if w.buffer.name == "agents" then return false end
  end
  return ned.window.current() == edit and edit.buffer == blocked:buffer()
]], "the agent opens in the main window and the list closes")
t.keys "M-m l b"
t.ok(t.lua [[ return ned.window.current() == edit and edit.buffer == source ]])
t.scheme "ned-adv360"

t.keys "M-x agents.next_waiting RET"
t.eq(t.lua [[ return ned.buffer.current() == blocked:buffer() ]], true, "the blocked session first")
t.keys "M-x agents.next_attention RET"
t.eq(t.lua [[ return ned.buffer.current() == ended:buffer() ]], true, "then the done one")
t.eq(t.lua [[ return ended:state() ]], "done", "the visited result stays on its row")
t.keys "M-x agents.next_attention RET"
t.eq(t.lua [[ return ned.buffer.current() == blocked:buffer() ]], true, "the blocked one again")

t.lua [[ blocked:report { state = "working" } ]]
t.keys "M-x agents.next_attention RET"
t.expect_echo "No agent needs attention"
local function bar() return t.lua "return ned.modeline.format()" end
t.ok(bar():find("● ●", 1, true), bar())
t.lua [[ outside:report { state = "working", source = "registry" } ]]
t.settle()
t.ok(bar():find("● ● ●", 1, true), "the external session also has a working dot: " .. bar())
t.lua [[ outside:report { state = "idle", source = "registry" } ]]
t.eq(t.lua [[ return outside:state() ]], "idle", "nor does its finished turn wait as done")
t.lua [[ for _, a in ipairs { blocked, busy, ended } do a:kill() end ]]

local marker = t.file("cold/.project", "")
t.file("cold/.ned/project.toml", 'format = 1\nname = "manual"\n')
local dir = marker:match("(.*)/%.project$")
t.keys "M-x agents.list RET"
t.lua(([[
  ned.opt.project.trusted_dirs = { %q }
  cold = ned.agents.external { kind = "claude", native_id = "cold", project = %q }
]]):format(dir, dir))
t.settle()
t.eq(t.lua [[ return cold:name() ]], "manual/claude")
t.ok(t.buffer("agents"):find("manual/claude", 1, true), t.buffer("agents"))
t.open(marker)
t.eq(t.lua [[ return cold:name() ]], "manual/claude")
t.ok(t.lua [[ return ned.agents.get("cold/claude") == nil ]])
