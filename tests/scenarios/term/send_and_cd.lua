-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term, proc

-- Terminal sends avoid executing multiline pastes and run directory changes before a pending draft.

local t = ned.test
t.area_keys()
if t.term.engine() ~= "ghostty" then
  print("term/send_and_cd: this build has no terminal engine")
  return
end

local function buffer_name(expr)
  return t.lua("return " .. expr .. ":buffer().name")
end

t.open(t.file("work/lines.txt", "echo first\necho second\n"))
t.lua [[
  edit = ned.window.current()
  ned.keymap.set("global", "<f7>", "terminal.send")
]]
local function send(from, to)
  t.lua(([[ edit:select() edit:set_selections({{ mark = %d, head = %d }}, { region = "active" }) ]]):format(from, to))
  t.keys "<f7>"
  t.settle()
end

local plain = t.file("plain-keys", "")
t.lua(([[ plain = ned.terminal.open { name = "plain", cmd = %s, placement = "hidden" } ]])
  :format(t.source(t.recorder(plain))))
t.ok(t.term.wait_screen(buffer_name("plain"), "ready", 10000), "the recorder runs")
send(0, 22)
t.expect_messages("has not enabled bracketed paste")
send(0, 11)
t.eq(t.term.wait_bytes(plain, "echo first", 10000), "echo first", "one line goes without its line break")
t.lua [[ plain:kill() ]]
t.settle()

local asks = t.file("bracketed-keys", "")
t.lua(([[ asks = ned.terminal.open { name = "asks", cmd = %s, placement = "hidden" } ]])
  :format(t.source(t.recorder(asks, "\\e[?2004h"))))
t.ok(t.term.wait_screen(buffer_name("asks"), "ready", 10000), "the recorder runs")
send(0, 22)
local pasted = "\27[200~echo first\necho second\27[201~"
t.eq(t.term.wait_bytes(asks, pasted, 10000), pasted, "a program that brackets pastes gets every line")
t.lua [[ asks:kill() ]]
t.settle()

if t.windows then
  local start = t.tmp()
  local there = t.file("other/check.txt", "cd-arrived\n"):match("^(.*)/check%.txt$")
  t.file("send here/check.txt", "region-arrived\n")
  t.open(t.file("send here/source.txt", "cat check.txt\n"))
  t.lua [[ ned.keymap.set("global", "<f6>", "terminal.send_region") ]]
  local function check(argv, ready)
    local name = t.lua(([[
      shell = ned.terminal.open { cmd = %s, cwd = %q, placement = "hidden" }
      return shell:buffer().name
    ]]):format(t.source(argv), start))
    if not ready then
      t.lua [[ shell:send_text("echo guest-''ready"); shell:send_keys("RET") ]]
      ready = "guest-ready"
    end
    t.ok(t.term.wait_screen(name, ready, 60000), t.term.screen(name))
    t.lua(([[
      ned.spawn(function()
        shell:cd(%q)
        shell:send_text("cat check.txt")
        shell:send_keys("RET")
      end)
    ]]):format(there))
    t.ok(t.term.wait_screen(name, "cd-arrived", 30000), t.term.screen(name))
    t.ok(t.lua [[ return ned.terminal.target() == shell ]])
    t.keys "<f6>"
    t.ok(t.term.wait_screen(name, "region-arrived", 30000), t.term.screen(name))
    t.lua [[ shell:kill() ]]
    t.settle()
  end
  local script = t.file("worker.ps1", [[
    $global:job = Start-Job { Start-Sleep 120 }
    function global:prompt { 'worker-' + [string]$global:job.State + '> ' }
  ]])
  check({ "powershell.exe", "-NoProfile", "-ExecutionPolicy", "Bypass", "-NoExit", "-File", script }, "worker-Running>")
  local distro = os.getenv("NED_TEST_WSL_DISTRO")
  if distro and distro ~= "" then check({ "wsl.exe", "-d", distro }) end
  return
end

local home = (t.file("home/.bashrc", "PS1='$ '\nPS2='continue> '\n"):gsub("/%.bashrc$", ""))
t.file("home/.zshrc", "PROMPT='%% '\nRPROMPT='[RIGHT]'\n")
local there = (t.file("there/file.txt", ""):gsub("/file%.txt$", ""))
t.resize(#there + 48, 24)
t.lua(([[ ned.env.set("HOME", %q) ]]):format(home))
-- macOS's bash starts with a notice about zsh, which would move the first prompt down.
t.lua [[ ned.env.set("BASH_SILENCE_DEPRECATION_WARNING", "1") ]]

local function open(shell, prompt, label)
  t.lua(([[
    ned.env.set("SHELL", %q)
    shell = ned.terminal.open { name = %q, placement = "window" }
  ]]):format(shell, label or shell))
  local name = buffer_name("shell")
  t.ok(t.term.wait_screen(name, prompt, 10000), shell .. " prompts: " .. (t.term.screen(name) or ""))
  return name
end

local function call(source, name)
  t.lua(([[
    called = nil
    ned.spawn(function()
      local ok, err = pcall(function() %s end)
      called = ok and "done" or tostring(err)
    end)
  ]]):format(source))
  for _ = 1, 1000 do
    t.settle()
    local said = t.lua "return called"
    if said then return said end
    t.term.wait_screen(name, "\0never shown", 10)
  end
  error(source .. " never ended: " .. (t.term.screen(name) or ""))
end

local function until_event(name, condition)
  for _ = 1, 1000 do
    t.settle()
    if condition() then return end
    t.term.wait_screen(name, "\0", 10)
  end
  error("No terminal event: " .. t.term.screen(name))
end

for shell, prompt in pairs { bash = "$", zsh = "%" } do
  if shell == "bash" or t.optional(shell) then
    local name = open(shell, prompt)
    t.eq(call(([[ shell:cd(%q) ]]):format(there), name), "done")
    if shell == "bash" then
      until_event(name, function()
        return (t.buffer("Messages") or ""):find("Terminal directory -> '" .. there .. "'", 1, true)
      end)
    end
    t.lua [[ shell:send_text("pwd") ]]
    t.term.type "RET"
    t.ok(t.term.wait_screen(name, "\n" .. there, 10000), t.term.screen(name) or "")
    local screen = t.term.screen(name)
    local _, prompts = screen:gsub("\n%" .. prompt .. " ?", "")
    t.ok(not screen:find("^C", 1, true) and prompts <= 2, shell .. " got no C-c: " .. screen)

    t.term.watch_output(name)
    t.lua [[ shell:send_text("; echo dra''ft") ]]
    t.ok(t.term.wait_screen(name, "; echo dra''ft", 10000), t.term.screen(name) or "")
    t.ok(t.term.wait_fitted(name, 10000), "the draft reached the editor")
    t.term.watch_output(name)
    t.lua [[ shell:send_keys("C-a") ]]
    t.ok(t.term.wait_fitted(name, 10000), "the shell moved the cursor")
    t.eq(call(([[ shell:cd(%q) ]]):format(home), name), "done")
    t.lua [[ shell:send_text("echo at-$PWD") ]]
    t.term.type "RET"
    t.ok(t.term.wait_screen(name, "\nat-" .. home, 10000), t.term.screen(name) or "")
    t.ok(not t.term.screen(name):find("\ndraft", 1, true), "the draft did not run: " .. t.term.screen(name))

    t.eq(call(([[ shell:run("echo fir''st; echo ra''n", { cwd = %q }) ]]):format(there .. "/missing"), name), "done")
    t.ok(not t.term.screen(name):find("\nran", 1, true), t.term.screen(name))
    t.eq(call(([[ shell:run("echo fir''st; echo ra''n-$PWD", { cwd = %q }) ]]):format(there), name), "done")
    t.ok(t.term.wait_screen(name, "\nfirst\nran-" .. there, 10000), t.term.screen(name) or "")
    t.eq(call([[ shell:run("echo earlier-$$; seq 500") ]], name), "done")
    t.ok(t.term.wait_screen(name, "\n500\n", 10000), t.term.screen(name))
    t.eq(call([[ shell:run("echo af''ter-$$", { clear = true }) ]], name), "done")
    t.ok(t.term.wait_screen(name, "after-", 10000), t.term.screen(name))
    t.eq(call([[ history = shell:read { source = "all" } ]], name), "done")
    t.ok(t.lua [[ return history:find("\nearlier%-%d+\n1\n") ~= nil ]], "the first output remains")
    if shell == "zsh" then
      t.eq(call([[ reply = shell:run("printf 'real%%'; false") ]], name), "done")
      t.eq(t.lua [[ return reply.output ]], "real%", "only the shell's marker is excluded")
      t.eq(t.lua [[ return reply.exit ]], 1)
    else
      t.eq(call([[ shell:run("true") ]], name), "done")
      t.ok(call([[ ned.command.run("terminal.copy_output") ]], name):find("produced no output", 1, true))
      local missing = there .. "/missing"
      t.eq(call(([[ shell:cd(%q) ]]):format(missing), name), "done")
      t.ok(t.term.wait_screen(name, "/missing:", 10000), t.term.screen(name))
      t.ok(not (t.echo() or ""):find(missing, 1, true), "a failed cd was not announced")
      -- PS2 still belongs to the input marked at PS1. A cd would complete the pending command.
      local result = home .. "/result"
      local pending = t.command_line { "printf", "one", ">", result, "&&" }
      t.lua(([[ shell:send_text(%q); shell:send_keys("RET") ]]):format(pending))
      t.ok(t.term.wait_screen(name, "continue>", 10000), t.term.screen(name) or "")
      local cd = ([[ shell:cd(%q) ]]):format(home)
      t.ok(call(cd, name):find("has not reported a prompt", 1, true), t.term.screen(name))
      t.lua [[ shell:send_keys("C-c") ]]
      t.ok(not io.open(result, "rb"), "the directory change did not complete the command")
    end
  end
end

-- Hold the first result until both submissions have reached the same prompt.
local slow = t.script([[
  stty -echo
  printf '\033]133;A\007slow> \033]133;B\007'
  IFS= read -r first
  IFS= read -r second
  printf '%s\n\033]133;C\007\033]133;D;0\007\033]7;kitty-shell-cwd://%s\007' "$first" "$PWD"
  printf '\033]133;A\007slow> \033]133;B\007%s\n\033]133;C\007\033]133;D;1\007' "$second"
  read end
]])
t.lua(([[
  shell = ned.terminal.open { name = "slow", cmd = %s, cwd = %q, placement = "hidden" }
  prompted, completed = false, 0
  shell:on("prompt", function() prompted = true end)
  shell:on("command_done", function() completed = completed + 1 end)
]]):format(t.source(slow), there))
until_event("slow", function() return t.lua "return prompted" end)
local missing = there .. "/not-there"
t.eq(call(([[ shell:cd(%q); shell:cd(%q) ]]):format(there, missing), "slow"), "done")
until_event("slow", function() return t.lua "return completed == 2" end)
t.ok(not (t.buffer("Messages") or ""):find(missing, 1, true), "the first result cannot confirm the second cd")
t.lua [[ shell:kill() ]]

t.lua [[ ned.opt.terminal.shell_integration = false ]]
local cd = ([[ shell:cd(%q) ]]):format(there)
local function unmarked(name)
  t.lua [[ shell:send_text("PROMPT_COMMAND='pwd; echo ready-$((++n))'"); shell:send_keys("RET") ]]
  t.ok(t.term.wait_screen(name, "\nready-1\n$", 10000), t.term.screen(name))
  t.eq(call(cd, name), "done")
  t.ok(t.term.wait_screen(name, "\n" .. there .. "\nready-2\n$", 10000), t.term.screen(name))
  t.eq(call(([[ shell:cd(%q) ]]):format(home), name), "done")
  t.ok(t.term.wait_screen(name, "\n" .. home .. "\nready-3\n$", 10000), t.term.screen(name))
  t.lua [[ shell:send_text("echo pending; ") ]]
  t.ok(t.term.wait_screen(name, "echo pending;", 10000))
  t.ok(call(cd, name):find("has not reported a prompt", 1, true), t.term.screen(name))
  t.lua [[ shell:send_keys("C-c") ]]
  t.ok(t.term.wait_screen(name, "\nready-4\n$", 10000), t.term.screen(name))
  t.lua [[ shell:send_text("read -p 'Name> ' reply"); shell:send_keys("RET") ]]
  t.ok(t.term.wait_screen(name, "\nName>", 10000))
  t.ok(call(cd, name):find("has not reported a prompt", 1, true), t.term.screen(name))
  t.lua [[ shell:send_keys("C-c") ]]
end
unmarked(open("bash", "$", "unmarked"))
t.lua [[
  shell = ned.terminal.open { cmd = {"bash", "--norc", "-i"}, env = { PS1 = "$ " },
    name = "explicit", placement = "window" }
]]
t.ok(t.term.wait_screen("explicit", "$", 10000))
unmarked("explicit")
