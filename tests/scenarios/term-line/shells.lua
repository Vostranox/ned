-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term, proc
-- Integrated shells let line mode edit the current input and return control to the program.

local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then
  print("term-line/shells: this build has no terminal engine")
  return
end
t.file(".project", "")
t.file("alpha-notes.txt", "alpha notes\n")
local home = (t.file("home/.bashrc", "PS1='$ '\n"):gsub("/%.bashrc$", ""))
t.file("home/.bash_history", "echo from-history-bash\n")
t.file("home/.zshrc", "PROMPT='%% '\nRPROMPT='[RIGHT]'\nHISTFILE=~/.zsh_history\nHISTSIZE=100\nSAVEHIST=100\n")
t.file("home/.zsh_history", "echo from-history-zsh\n")
t.file("home/.local/share/fish/fish_history", "- cmd: echo from-history-fish\n  when: 1700000000\n")
t.file("home/.config/fish/config.fish", table.concat({
  "function fish_greeting; end",
  "function fish_prompt; echo -n 'λ ❯ '; end",
  "set -g fish_autosuggestion_enabled 0",
}, "\n") .. "\n")
t.lua(([[
  ned.env.set("HOME", %q)
  ned.env.set("XDG_CONFIG_HOME", %q)
  ned.env.set("XDG_DATA_HOME", %q)
  ned.env.set("LANG", "C.UTF-8")
  ned.option.set("terminal.line_mode", true)
]]):format(home, home .. "/.config", home .. "/.local/share"))

local function state(name)
  return t.lua(([[
    for _, term in ipairs(ned.terminal.list()) do
      if term:buffer().name == %q then return term:state() end
    end
  ]]):format(name))
end

local function wait_state(name, want, what)
  for _ = 1, 500 do
    t.settle()
    if state(name) == want then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error(("%s: still %s, not %s"):format(what, tostring(state(name)), want))
end

local function quiet()
  for _ = 1, 4 do
    t.proc.run("sleep", "0.1")
    t.settle()
  end
end

local function editing()
  return (t.lua [[ return ned.buffer.current():text() ]] or ""):find("^Edit input: ") ~= nil
end

local function type_keys(text)
  local keys = {}
  for c in text:gmatch(".") do
    keys[#keys + 1] = c == " " and "SPC" or c
  end
  t.term.type(table.concat(keys, " "))
end

local function input()
  local text
  for _ = 1, 200 do
    t.settle()
    text = t.lua [[ return ned.buffer.current():text() ]] or ""
    if text:find("^Edit input: ") then
      return (text:gsub("^Edit input: ", ""))
    end
    t.proc.run("sleep", "0.02")
  end
  error("the line editor did not open: " .. text .. " " .. (t.echo() or ""))
end

local function point_line()
  return t.lua [[
    local w = ned.window.current()
    return w.buffer:line(w.buffer:line_col(w:selections()[1].head).line)
  ]]
end

local function open(shell)
  t.lua(([[ ned.env.set("SHELL", %q) ]]):format(shell))
  t.keys "M-x"
  t.type "terminal.new_tab"
  t.keys "RET"
  return t.lua [[ local all = ned.terminal.list() return all[#all]:buffer().name ]]
end


local function edit(name, what)
  t.keys "M-m x"
  t.eq(state(name), "copy", what .. ": M-m x gives normal state")
  t.keys "t"
  return input()
end

local function line_mode(shell, prompt)
  local name = open(shell)
  t.ok(t.term.wait_screen(name, (prompt:gsub("%s+$", "")), 10000), shell .. ": its prompt")
  quiet()
  t.eq(state(name), "char", shell .. ": char state at the prompt")

  t.keys "M-m x"
  t.eq(state(name), "copy", shell .. ": M-m x gives normal state")
  t.ok(not (t.echo() or ""):find("Line:", 1, true), "no keys on entry to line mode")
  t.keys "t"
  t.eq(input(), "", shell .. ": the line editor opens on the empty line")
  t.eq(t.lua [[ return ned.modal.current() ]], "insert", shell .. ": in insert state")
  local own = "echo from-history-" .. shell:match("[^/]+$")
  t.keys "M-p"
  t.eq(input(), own, shell .. ": M-p walks the shell's own history first")
  t.keys "M-n"
  t.eq(input(), "", shell .. ": and M-n back to the input")
  t.type "echo one two"
  t.ok(t.term.wait_screen(name, prompt .. "echo one two", 5000),
    shell .. ": the shell shows the line as it is edited: " .. (t.term.screen(name) or ""))
  t.keys "RET"
  t.ok(t.term.wait_screen(name, "\none two\n", 10000), shell .. ": the edited line ran")
  t.eq(state(name), "char", shell .. ": RET gives the program the keys")
  quiet()
  t.eq(state(name), "char", shell .. ": the next prompt leaves them")

  t.keys "M-m x"
  t.keys "e"
  t.eq(point_line(), "one two", shell .. ": a normal-state motion reads the output")
  t.keys "t"
  t.eq(input(), "", shell .. ": point off the line opens it at the shell's cursor")
  t.keys "M-p"
  t.eq(input(), "echo one two", shell .. ": M-p walks the shell's history, newest first")
  t.type " three"
  t.keys "RET"
  t.ok(t.term.wait_screen(name, "\none two three\n", 10000), shell .. ": the line from the history ran")
  t.eq(state(name), "char", shell .. ": char state again")

  type_keys "echo kept"
  t.ok(t.term.wait_screen(name, prompt .. "echo kept", 5000), shell .. ": typed at the prompt")
  t.eq(edit(name, shell), "echo kept", shell .. ": the editor opens the shell's line")
  t.type " more"
  t.ok(t.term.wait_screen(name, prompt .. "echo kept more", 5000), shell .. ": shown in place")
  t.keys "ESC ESC"
  for _ = 1, 200 do
    t.settle()
    if not editing() and not (t.term.screen(name) or ""):find(prompt .. "echo kept more", 1, true) then
      break
    end
    t.proc.run("sleep", "0.02")
  end
  t.ok(not editing(), shell .. ": ESC ESC closes the editor")
  t.ok(t.term.wait_screen(name, prompt .. "echo kept", 2000)
    and not (t.term.screen(name) or ""):find(prompt .. "echo kept more", 1, true),
    shell .. ": ESC ESC puts the shell's line back: " .. (t.term.screen(name) or ""))
  t.eq(state(name), "copy", shell .. ": in normal state, as before")
  t.keys "M-m x"
  t.term.type "RET"
  t.ok(t.term.wait_screen(name, "\nkept\n", 10000), shell .. ": the shell's own line ran, exactly")

  t.eq(edit(name, shell), "", shell .. ": the editor on the next line")
  t.type "cat alpha-n"
  t.ok(t.term.wait_screen(name, prompt .. "cat alpha-n", 5000), shell .. ": shown in place")
  t.keys "TAB"
  t.settle()

  wait_state(name, "char", shell .. ": TAB gives the shell the keys")
  t.ok(not editing(), shell .. ": and closes the editor")
  t.ok(t.term.wait_screen(name, prompt .. "cat alpha-notes.txt", 5000),
    shell .. ": the shell completes the file itself: " .. (t.term.screen(name) or ""))
  t.ok(not (t.term.screen(name) or ""):find("\nalpha notes\n", 1, true), shell .. ": not run")
  t.term.type "RET"
  t.ok(t.term.wait_screen(name, "\nalpha notes\n", 10000), shell .. ": the shell ran its line")
  quiet()
  t.eq(state(name), "char", shell .. ": char state at the next prompt")
  local family = shell:match("[^/]+$")
  if family == "bash" then
    -- Simulate a report consumed before a refused write. The next request can recreate it.
    local consume = [[mv "$__ned_input" "$HOME/previous-report" && echo consumed]]
    t.lua(([[ local tr = ned.terminal.of(ned.buffer.get(%q)); tr:send_text(%q); tr:send_keys("RET") ]]):format(name, consume))
    t.ok(t.term.wait_screen(name, "\nconsumed\n", 5000), "the report file is gone")
    t.eq(edit(name, shell), "", "the next edit requests a fresh report")
    t.keys "ESC ESC"
    wait_state(name, "copy", "the new draft closes")
    t.keys "M-m x"
  end
  local replacement = ({
    bash = [[PS1='theme> '; PROMPT_COMMAND=("PS1='theme> '")]],
    zsh = [[theme_prompt() { PS1='theme> ' }; precmd_functions+=(theme_prompt)]],
    fish = [[function fish_prompt; echo -n 'theme> '; end]],
  })[family]
  if replacement then
    t.lua(([[ tr = ned.terminal.of(ned.buffer.get(%q)); tr:send_text(%q); tr:send_keys("RET") ]]):format(name, replacement))
    t.ok(t.term.wait_screen(name, "\ntheme>", 10000), shell .. ": the new prompt appeared")
  else
    t.lua(([[ tr = ned.terminal.of(ned.buffer.get(%q)) ]]):format(name))
  end
  t.lua [[ tr:send_text("sleep 30"); tr:send_keys("RET") ]]
  for _ = 1, 200 do
    if t.lua [[ local a = tr:activity(); return a.state == "running" and a.command == "sleep 30" ]] then break end
    t.term.wait_screen(name, "\0never", 25)
    t.settle()
  end
  t.eq(t.lua [[ return tr:activity().command ]], "sleep 30", shell .. ": quiet running command")
  t.lua [[ tr:send_keys("C-c") ]]
  for _ = 1, 200 do
    if t.lua [[ return tr:activity().state ]] == "finished" then break end
    t.term.wait_screen(name, "\0never", 25)
    t.settle()
  end
  t.eq(t.lua [[ return tr:activity().exit ]], 130, shell .. ": interrupted command")
  for _, step in ipairs({{ "false", 1 }, { "true", 0 }}) do
    t.lua(([[ tr:send_text(%q); tr:send_keys("RET") ]]):format(step[1]))
    for _ = 1, 200 do
      if t.lua [[ return tr:activity().command ]] == step[1] and t.lua [[ return tr:activity().state ]] == "finished" then break end
      t.term.wait_screen(name, "\0never", 25)
      t.settle()
    end
    t.eq(t.lua [[ return tr:activity().command ]], step[1], shell .. ": marked command after replacing the prompt")
    t.eq(t.lua [[ return tr:activity().exit ]], step[2], shell .. ": most recent exit")
    local bar = t.lua [[ return ned.modeline.format() ]]
    t.eq(bar:find("✗", 1, true) ~= nil, step[2] ~= 0, shell .. ": mode line follows the last command")
  end
  t.lua [[ tr:send_keys("C-l"); tr:send_text("echo recovered"); tr:send_keys("RET") ]]
  t.ok(t.term.wait_screen(name, "\nrecovered\n", 10000), shell .. ": output after clearing the screen")
  quiet()
  t.keys "M-m x #"
  t.settle()
  local selected = t.lua [[
    local sel = ned.window.current():selections()[1]
    local mark = sel.mark or sel.head
    return ned.buffer.current():text(math.min(sel.head, mark), math.max(sel.head, mark))
  ]]
  t.eq((selected:gsub("%s+$", "")), "recovered", shell .. ": selecting from the fresh prompt after clear")
end

local shells = {
  { "bash", "$ " },
  { "zsh", "% " },
  { "fish", "λ ❯ " },
}
t.shell_scripts()
for _, shell in ipairs(shells) do
  -- bash reads its line for ned from 4.0 on (macOS's /bin/bash is 3.2).
  local path
  if shell[1] == "bash" then
    path = t.line_bash()
  else
    path = t.which(shell[1])
  end
  if path then
    line_mode(path, shell[2])
  else
    print("term-line/shells: no " .. shell[1] .. " here")
  end
end
