-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Restoring terminal and compilation buffers must never rerun their saved commands automatically.
-- ext: proc, api

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.prompt.inline_reveal = "always" ]]
t.proc.posix_shell()
if t.windows then
  t.windows_user_shell()
end

local function wait_for(ready, what)
  for _ = 1, 500 do
    t.settle()
    if ready() then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s"):format(what, t.buffer("Messages") or ""))
end

local file = t.file("work/listed.txt", "x\n")
local dir = file:match("^(.*)/listed%.txt$")
t.open(file)
wait_for(function() return t.lua "return ned.buffer.current().name" == "listed.txt" end, "the visited file")

t.lua [[ ned.window.current():split("right") ]]
local listing = t.lua(([[
  local listing = ned.dir.open(%q)
  listing.name = "work tree"
  return listing.name
]]):format(dir))

local engine = t.term.engine() == "ghostty"
local term_name
if engine then
  term_name = t.lua(([[
    local term = ned.terminal.open {
      cmd = { "sh", "-c", "echo ANSWER-$((6*7))-${1:-original}", "sh" }, cwd = %q, name = "answer", placement = "hidden",
    }
    assert(term:name() == "answer")
    return term:rename("build<2>")
  ]]):format(dir))
  t.ok(t.term.wait_screen(term_name, "ANSWER-42-original", 10000), "the command ran in its terminal")
  t.ok(t.term.wait_exit(term_name, 10000), "the saved command exited")
  t.lua(([[
    for _, w in ipairs(ned.window.list()) do
      if w.buffer.name == "listed.txt" then w:set_buffer(ned.buffer.get(%q)) end
    end
  ]]):format(term_name))
end
t.lua(([[
  local run = ned.compile.run { command = "echo RAN-$((40+2))-$TERM", cwd = %q, profile = "dumb" }
  ned.spawn(function() compiled = run:wait() end)
]]):format(dir))
wait_for(function() return t.lua "return compiled ~= nil" end, "the compilation")
t.ok(t.buffer("compile"):find("RAN%-42"), "it ran once, before the session was saved")
local shown = t.lua [[
  local out = {}
  for _, w in ipairs(ned.window.list()) do out[#out + 1] = w.buffer.name end
  table.sort(out)
  return table.concat(out, " ")
]]
t.ok(shown:find("compile", 1, true) and shown:find(listing, 1, true), shown)

local kinds = t.lua [[
  local out = {}
  for _, b in ipairs(ned.session.capture().buffers) do out[b.name] = b.kind end
  return out
]]
t.eq(kinds["compile"], "compile")
t.eq(kinds[listing], "dir")
if engine then
  t.ok(shown:find(term_name, 1, true), "the snapshot shows the terminal: " .. shown)
  t.eq(kinds[term_name], "terminal")
end
t.keys "M-x session.save RET"
t.expect_echo "Session saved"

t.keys "C-x 1"
local gone = { "compile", listing }
if engine then
  gone[#gone + 1] = term_name
end
for _, name in ipairs(gone) do
  t.lua(([[ ned.spawn(function() ned.buffer.get(%q):kill() end) ]]):format(name))
end
wait_for(function()
  for _, name in ipairs(gone) do
    if t.lua(("return ned.buffer.get(%q) ~= nil"):format(name)) then return false end
  end
  return true
end, "the original buffers to close")
-- Settling records the buffer kills immediately, so restore from the earlier snapshot.
t.keys "M-x session.restore_snapshot RET"
t.ok(t.api.wait_screen("Restore snapshot", 10000), t.screen())
t.keys "RET"
wait_for(function()
  return (t.buffer("Messages") or ""):find("Restored", 1, true) ~= nil
end, "the restore")

local compilation = t.buffer("compile")
local restored = "^'echo RAN%-%$%(%(40%+2%)%)%-%$TERM' in [^\n]*   ○ restored, not run: g runs it\n\n$"
t.ok(compilation:match(restored), ("its header alone, the command not run again: %q"):format(compilation))
t.ok(t.buffer(listing):find("listed%.txt"), "the directory is listed again")
if engine then
  t.lua(([[ ned.window.current():set_buffer(ned.buffer.get(%q)) ]]):format(term_name))
  t.resize(240, 40)
  t.ok(t.term.wait_screen(term_name, "ANSWER-$((6*7))-${1:-original}' sh", t.windows and 60000 or 10000),
    "the program is typed:\n" .. t.term.screen(term_name) .. "\n" .. (t.buffer "Messages" or ""))
  t.lua [[ ned.opt.terminal.default_target = "answer" ]]
  t.eq(t.lua [[ return ned.terminal.target():name() ]], term_name, "original destination after restore")
  t.lua(([[ ned.terminal.of(ned.buffer.get(%q)):send_text(" edited") ]]):format(term_name))
  t.ok(t.term.wait_screen(term_name, "sh edited", 10000), "the edit reached the pending command")
  t.lua(([[ ned.terminal.of(ned.buffer.get(%q)):send_keys("RET") ]]):format(term_name))
  t.ok(t.term.wait_screen(term_name, "ANSWER-42-edited", 10000), "Enter ran the edited command")
  t.ok(not t.term.screen(term_name):find("ANSWER-42-original", 1, true), "the original command never ran")
end

if engine and not t.windows then
  -- The command can print its answer before it gives the terminal back to sh.
  t.lua(([[
    local shell = ned.terminal.of(ned.buffer.get(%q))
    shell:send_text("exit")
    shell:send_keys("RET")
  ]]):format(term_name))
  wait_for(function() return t.lua(("return ned.buffer.get(%q) == nil"):format(term_name)) end, "closing sh")
  local home = t.file("home/.bashrc", "PS1='plain> '\n"):match("^(.*)/%.bashrc$")
  t.lua(([[
    ned.env.set("HOME", %q)
    ned.opt.terminal.shell = "bash"
    ned.opt.terminal.shell_integration = false
  ]]):format(home))
  t.keys "M-x session.restore_snapshot RET"
  t.ok(t.api.wait_screen("Restore snapshot", 10000), t.screen())
  t.keys "RET"
  t.ok(t.term.wait_screen(term_name, "plain>", 10000), "Bash started without integration")
  t.lua(([[ ned.window.current():set_buffer(ned.buffer.get(%q)) ]]):format(term_name))
  t.ok(not t.term.screen(term_name):find("ANSWER-", 1, true), "no automatic insertion at an unmarked prompt")
  t.keys "M-m i"
  t.ok(t.api.wait_screen("ANSWER-$((6*7))-${1:-original}", 5000), t.screen())
  t.type(" manual")
  t.keys "RET"
  t.ok(t.term.wait_screen(term_name, "sh manual", 10000), t.term.screen(term_name))
  t.ok(not t.term.screen(term_name):find("ANSWER-42", 1, true), "editing did not run the draft")
  t.term.type("RET")
  t.ok(t.term.wait_screen(term_name, "ANSWER-42-manual", 10000), t.term.screen(term_name))
end

t.lua(([[ ned.compile.run { command = "echo OTHER-$((1+1))", cwd = %q, buffer = "compile: other" } ]]):format(t.tmp()))
wait_for(function()
  return (t.buffer("compile: other") or ""):find("OTHER%-2") ~= nil
end, "another compilation")
t.lua [[
  for _, v in ipairs(ned.view.list()) do
    if v.buffer.name == "compile" then v:select() return end
  end
  ned.view.current():set_buffer(ned.buffer.get("compile"))
]]
t.lua [[ ned.buffer.current().name = "results" ]]
t.keys "g"
wait_for(function()
  return (t.buffer("results") or ""):find("RAN%-42%-dumb") ~= nil
end, "g running the restored command in the renamed buffer")
t.eq(t.buffer("compile"), nil, "no new compile buffer")

t.lua [[
  ned.tab.new { name = "previous", buffer = ned.buffer.get("results") }
  ned.tab.select(1)
  for _, w in ipairs(ned.window.list()) do
    if w.buffer.name == "results" then w:set_buffer(ned.buffer.get("listed.txt")) end
  end
]]
t.keys "M-x session.save RET"
t.expect_echo "Session saved"
t.lua [[ ned.tab.close_others() ned.spawn(function() ned.buffer.get("results"):kill() end) ]]
t.settle()
t.keys "M-x session.restore RET"
wait_for(function() return #t.lua "return ned.tab.list()" == 2 end, "the hidden output")
t.ok(t.buffer("results"):find("This compile buffer", 1, true), t.buffer("results"))
t.lua(([[
  local run = ned.compile.run { command = "echo RAN-$((40+2))", cwd = %q }
  ned.spawn(function() newer = run:wait(); newest = run:buffer() end)
]]):format(dir))
wait_for(function() return t.lua "return newer ~= nil" end, "newer output")
local newer = t.buffer("compile")
t.ok(newer:find("RAN%-42"), newer)
t.lua [[ ned.keys.set("compile-output", "<f7>", "compile.recompile") ]]
t.lua [[ ned.tab.select("previous") ]]
local rebound = restored:gsub("g runs it", "<f7> runs it")
wait_for(function() return (t.buffer("results") or ""):match(rebound) end, "the older header")
t.eq(t.buffer("compile"), newer)
t.ok(t.lua [[ return newest == ned.buffer.get("compile") and newest ~= ned.buffer.current() ]])
t.keys "<f7>"
wait_for(function() return (t.buffer("results") or ""):find("RAN%-42") end, "the older command")
t.eq(t.buffer("compile"), newer)
t.lua(([[
  local run = ned.compile.run { command = "echo LAST-$((8+1))", cwd = %q }
  ned.spawn(function() latest = run:wait() end)
]]):format(dir))
wait_for(function() return t.lua "return latest ~= nil" end, "another project run")
t.ok(t.buffer("compile"):find("LAST%-9"), t.buffer("compile"))
t.ok(t.buffer("results"):find("RAN%-42"), t.buffer("results"))
