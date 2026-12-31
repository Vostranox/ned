-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term, proc

-- On ConPTY, PowerShell exposes its input and history to line mode while cmd keeps its keys.

local t = ned.test
t.scheme "ned-adv360"
if t.lua [[ return ned.os ]] ~= "windows" then
  print("term-line/windows: PowerShell and cmd run on Windows only")
  return
end
if t.term.engine() ~= "ghostty" then
  print("term-line/windows: this build has no terminal engine")
  return
end
t.file(".project", "")
t.file("sub/x.txt", "x\n")
local runs = t.file("runs", "")
t.file("record.cmd", '@echo %*>>"%~dp0runs"\r\n@echo %*\r\n')
local appdata = t.file("home/AppData/Roaming/Microsoft/Windows/PowerShell/PSReadLine/ConsoleHost_history.txt",
  "echo from-history-powershell\n"):match("^(.*)[/\\]Microsoft[/\\]")
-- PSReadLine finds its history under the profile (.NET's ApplicationData folder follows USERPROFILE).
t.lua(([[
  ned.env.set("USERPROFILE", %q)
  ned.env.set("APPDATA", %q)
  ned.option.set("terminal.line_mode", true)
]]):format(appdata:match("^(.*)[/\\]AppData[/\\]"), appdata))

local function pause(ms)
  t.term.wait_screen(t.lua [[ return term:buffer().name ]], "\0never shown", ms)
  t.settle()
end

local function quiet()
  for _ = 1, 4 do
    pause(100)
  end
end

local function wait(check, what)
  for _ = 1, 1500 do
    t.settle()
    if check() then
      return
    end
    pause(20)
  end
  error(what)
end

local function open(shell)
  t.lua(([[ ned.option.set("terminal.shell", %q) ]]):format(shell))
  t.keys "M-x"
  t.type "terminal.new_tab"
  t.keys "RET"
  return t.lua [[
    local all = ned.terminal.list()
    _G.term = all[#all]
    _G.codes, _G.dirs = {}, {}
    term:on("command_done", function(ev) codes[#codes + 1] = ev.args[1] == nil and "none" or ev.args[1] end)
    term:on("cwd", function(ev) dirs[#dirs + 1] = tostring(ev.args[1]) end)
    return term:buffer().name
  ]]
end

local function result_after(before, line)
  wait(function() return t.lua [[ return #codes ]] > before end, line .. ": the block did not end: "
    .. (t.term.screen(t.lua [[ return term:buffer().name ]]) or "") .. " messages: " .. t.buffer("Messages"))
  return t.lua(("return codes[%d]"):format(before + 1))
end

local function run(line)
  local before = t.lua [[ return #codes ]]
  t.lua(([[ term:send_text(%q) term:send_keys("RET") ]]):format(line))
  return result_after(before, line)
end

-- A second execution can still be queued when the first prompt arrives.
-- Both shells append to the same log before printing the recorded argument.
local expected = ""
local function ran_once(name, before, argument, code)
  t.ok(t.term.wait_screen(name, "\n" .. argument .. "\n", 10000), t.term.screen(name))
  t.eq(result_after(before, argument), code, "the whole line ran")
  local marker = "after-" .. argument
  t.eq(run("echo " .. marker), code, "the following command completed")
  t.ok(t.term.wait_screen(name, "\n" .. marker .. "\n", 10000), t.term.screen(name))
  expected = expected .. argument .. "\r\n"
  t.eq(t.term.bytes(runs), expected, "only the intended lines ran, in order")
  t.eq(t.lua [[ return #codes ]], before + 2, "one command and its marker")
end

local function withdrawn_preview(name)
  -- Force deletion to win the race with the PSReadLine draft reader.
  local check = [=[
    Write-Error 'user-error' -ErrorAction SilentlyContinue;
    $prior = $Error[0];
    $count = $Error.Count;
    $file = "$global:__ned_input.draft.9001";
    [IO.File]::WriteAllText($file, 'withdrawn');
    [IO.File]::Delete($file);
    $draft = __ned_read_draft 9001;
    if ($prior.Exception.Message -eq 'user-error' -and $null -eq $draft -and $count -eq $Error.Count -and
        [object]::ReferenceEquals($prior, $Error[0])) { 'error-kept' }
  ]=]
  t.eq(run(check:gsub("\n", " ")), 0, "reading a withdrawn preview")
  t.ok(t.term.wait_screen(name, "\nerror-kept\n", 10000), "the user's error is still first")
end

local function input(previous)
  local text
  for _ = 1, 500 do
    t.settle()
    text = t.lua [[ return ned.buffer.current():text() ]] or ""
    local line = text:match("^Edit input: (.*)$")
    if line and line ~= previous then
      return line
    end
    pause(20)
  end
  error("the line editor did not update: " .. text .. " " .. (t.echo() or ""))
end

local ps = open("powershell -NoLogo")
t.ok(t.term.wait_screen(ps, "PS ", 60000), "PowerShell prompts: " .. (t.term.screen(ps) or ""))
pause(3000)
t.eq(run("cmd /c exit 3"), 3, "a native program's exit code")
t.eq(run("cmd /c exit 3"), 3, "the same exit code again")
t.eq(run("Get-Item no-such-file"), 1, "a failing cmdlet")
t.eq(run("Write-Output ok"), 0, "a command that succeeded")
t.eq(t.lua [[ return term:activity().exit ]], 0, "success replaces the failing native or cmdlet status")
t.ok(not (t.lua [[ return ned.modeline.format() ]]):find("✗", 1, true), "PowerShell cleared the failure mark")
local ended = t.lua [[ return #codes ]]
t.lua [[ term:send_keys("RET") ]]
t.ok(t.term.wait_screen(ps, "ok\nPS ", 10000), "an empty Enter draws the prompt again")
quiet()
t.eq(t.lua [[ return #codes ]], ended, "an empty Enter ends no block")
t.eq(run("cd sub"), 0, "cd")
wait(function() return (t.lua [[ return dirs[#dirs] ]] or ""):find("[/\\]sub$") ~= nil end,
  "the directory follows cd: " .. tostring(t.lua [[ return dirs[#dirs] ]]))
run("cd ..")
ended = t.lua [[ return #codes ]]

t.keys "M-m x"
t.eq(t.lua [[ return term:state() ]], "copy", "M-m x gives normal state")
t.keys "t"
local initial = input()
t.eq(initial, "", "the line editor opens on the empty line")
-- The first history step can still be waiting for PSReadLine while the prompt is open.
t.keys "M-p"
t.eq(input(initial), "cd ..", "M-p walks PSReadLine's history, newest first")
local walked = 1
while input() ~= "echo from-history-powershell" and walked < 10 do
  t.keys "M-p"
  walked = walked + 1
end
t.eq(input(), "echo from-history-powershell", "and on to its history file's line")
for _ = 1, walked do
  t.keys "M-n"
end
t.eq(input(), "", "M-n back to the input")
t.type [[.\record.cmd one]]
t.ok(t.term.wait_screen(ps, [[> .\record.cmd one]], 10000),
  "PowerShell shows the line as it is edited: " .. (t.term.screen(ps) or ""))
t.eq(t.lua [[ return #codes ]], ended, "history and previews ran no command")
t.type "-two"
t.keys "RET"
ran_once(ps, ended, "one-two", 0)
t.eq(t.lua [[ return term:state() ]], "char", "RET gives the program the keys")

-- After console key events, ConPTY no longer interprets a lone ESC as the Escape key.
t.lua [[ term:send_text("abc") ]]
t.ok(t.term.wait_screen(ps, "> abc", 10000), "typed at the prompt: " .. (t.term.screen(ps) or ""))
t.lua [[ term:send_keys("ESC") ]]
pause(700)
t.eq(run("Write-Output esc-ok"), 0, "the Escape key cleared the line: " .. (t.term.screen(ps) or ""))
t.ok(t.term.wait_screen(ps, "\nesc-ok\n", 10000), "the line ran alone: " .. (t.term.screen(ps) or ""))

ended = t.lua [[ return #codes ]]
t.lua [[ term:send_text(".\\record.cmd kept") ]]
t.ok(t.term.wait_screen(ps, [[> .\record.cmd kept]], 10000), "typed at the prompt")
t.keys "M-m x"
t.keys "t"
t.eq(input(), [[.\record.cmd kept]], "the editor opens the shell's line")
t.type " more"
t.ok(t.term.wait_screen(ps, [[> .\record.cmd kept more]], 10000), "shown in place")
t.keys "ESC ESC"
wait(function()
  local screen = t.term.screen(ps) or ""
  return screen:find([[> .\record.cmd kept]], 1, true) and not screen:find("kept more", 1, true)
end, "ESC ESC puts the shell's line back: " .. (t.term.screen(ps) or ""))
t.keys "M-m x"
t.eq(t.lua [[ return #codes ]], ended, "restoring the draft did not run it")
t.term.type "- h e r e RET"
ran_once(ps, ended, "kept-here", 0)
withdrawn_preview(ps)

local function replace_prompt()
  run("function global:prompt { 'theme> ' }")
  t.eq(run("cmd /c exit 2"), 2, "the replacement prompt reports failure")
  t.ok((t.lua [[ return ned.modeline.format() ]]):find("✗ 2", 1, true), "failure appears after replacement")
  t.eq(run("Write-Output recovered"), 0, "success after the prompt replacement")
  t.eq(t.lua [[ return term:activity().exit ]], 0, "the terminal retains the latest result")
  t.ok(not (t.lua [[ return ned.modeline.format() ]]):find("✗", 1, true), "success clears the failure mark")
end
replace_prompt()

-- Delay an already wrapped theme between the exit mark and the next input mark.
run([[function global:prompt { if ($global:hold) { [Console]::Write('waiting-' + $global:hold); while (!(Test-Path "$env:USERPROFILE\$global:hold")) { Start-Sleep -Milliseconds 10 }; $global:hold = $false }; 'theme> ' }]])
local function blocked_prompt(tag)
  local before = t.lua [[ return #codes ]]
  t.lua(([[ term:send_text("$global:hold = '%s'; cmd /c exit 7") term:send_keys("RET") ]]):format(tag))
  t.ok(t.term.wait_screen(ps, "waiting-" .. tag, 10000), "the prompt hook has started")
  t.eq(result_after(before, "cmd /c exit 7"), 7, "the exit mark precedes the slow theme and keeps its status")
  t.keys "M-m i"
end

blocked_prompt("release")
t.advance(300)
t.ok((t.echo() or ""):find("Waiting for the shell's command line", 1, true), t.screen())
t.file("home/release", "")
t.eq(input(), "", "the next prompt supplies the line")
t.keys "C-g"

-- The suffix alone would be a valid PowerShell command.
blocked_prompt("split")
t.type [[.\record.cmd ]]
t.advance(300)
t.ok((t.echo() or ""):find("Waiting for the shell's command line", 1, true), t.screen())
t.keys "p w d RET"
ended = t.lua [[ return #codes ]]
t.file("home/split", "")
ran_once(ps, ended, "pwd", 0)

if t.which("pwsh") then
  local seven = open("pwsh -NoLogo")
  t.ok(t.term.wait_screen(seven, "PS ", 60000), "PowerShell 7 prompts")
  replace_prompt()
  withdrawn_preview(seven)
end

-- Keep the draft on one row regardless of the project path. Use t.shell only
-- for PROMPT because its /K argument would disable ned's prompt marks.
local cmd_prompt = "cmd>"
t.shell(cmd_prompt)
local cmd = open("cmd.exe /D")
t.ok(t.term.wait_screen(cmd, cmd_prompt, 30000), "cmd prompts: " .. (t.term.screen(cmd) or ""))
-- The first builtin has no child process and cmd marks no output.
t.lua [[ term:send_text("set /p answer=name?") term:send_keys("RET") ]]
t.ok(t.term.wait_screen(cmd, "\nname?", 10000), "the command asks: " .. (t.term.screen(cmd) or ""))
t.lua [[
  _G.sent, _G.moved, _G.picked = nil, nil, nil
  ned.spawn(function()
    local home = ned.env.get("USERPROFILE")
    local ok, err = pcall(function() term:run("echo sent", { timeout_ms = 1000 }) end)
    _G.sent = ok and "sent" or tostring(err)
    ok, err = pcall(function() term:cd(home) end)
    _G.moved = ok and "moved" or tostring(err)
    ok, err = pcall(ned.command.run, "terminal.cd", { home, term:buffer() })
    _G.picked = ok and "moved" or tostring(err)
  end)
]]
wait(function() return t.lua [[ return picked ]] ~= nil end, "the three sends ended")
t.ok(t.lua [[ return sent ]]:find("is busy", 1, true), "direct run: " .. t.lua [[ return sent ]])
t.ok(t.lua [[ return moved ]]:find("is busy", 1, true), "direct cd: " .. t.lua [[ return moved ]])
t.ok(t.lua [[ return picked ]]:find("is busy", 1, true), "picker cd: " .. t.lua [[ return picked ]])
quiet()
t.eq(run("nobody"), "none", "the command got its own answer")
t.eq(run("cmd /c exit 3"), "none", "cmd ends a block at its next prompt, without a status")
t.eq(run("echo recovered"), "none", "cmd ends the successful command at its next prompt")
t.eq(t.lua [[ return term:activity().exit ]], nil, "cmd carries no failure into the next command")
t.ok(not (t.lua [[ return ned.modeline.format() ]]):find("✗", 1, true), "cmd's unreported status stays neutral")
t.eq(t.lua [[ return term:state() ]], "char", "char state at the prompt")
run("cd sub")
wait(function() return (t.lua [[ return dirs[#dirs] ]] or ""):find("[/\\]sub$") ~= nil end,
  "cmd's directory follows cd: " .. tostring(t.lua [[ return dirs[#dirs] ]]))
ended = t.lua [[ return #codes ]]
local draft = [[..\record.cmd draft]]
t.lua(([[ term:send_text(%q) ]]):format(draft))
t.ok(t.term.wait_screen(cmd, cmd_prompt .. draft, 10000),
  "cmd shows the unfinished line: " .. (t.term.screen(cmd) or ""))
t.keys "M-m x"
t.eq(t.lua [[ return term:state() ]], "copy", "M-m x gives normal state")
t.keys "t"
wait(function() return (t.echo() or ""):find("without ned's integration of its line (cmd", 1, true) ~= nil end,
  "the echo area says why cmd keeps the keys: " .. (t.echo() or ""))
t.eq(t.lua [[ return #codes ]], ended, "leaving copy mode did not submit cmd's line")
t.eq(t.lua [[ return term:state() ]], "char", "cmd has the keys again")
t.term.type "- k e p t RET"
ran_once(cmd, ended, "draft-kept", "none")
