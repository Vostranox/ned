-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: term, proc
-- Shell integration lets the user edit a wrapped command line without losing the cursor position.

local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then
  print("term/edit_input: this build has no terminal engine")
  return
end
t.file(".project", "")
local home = (t.file("home/.bashrc", table.concat({
  "PS1='🦀 $ '",
  "HISTCONTROL=ignorespace",
  [[bind '"\C-a": next-history']],
  [[bind '"\C-k": previous-history']],
}, "\n") .. "\n"):gsub("/%.bashrc$", ""))
t.file("home/.zshrc", table.concat({
  "PROMPT='%% '",
  "RPROMPT='[RIGHT]'",
  "bindkey '^A' down-line-or-history",
  "bindkey '^K' up-line-or-history",
}, "\n") .. "\n")
-- Reading the line requires Bash 4. macOS ships Bash 3.2, so use zsh there.
local line_bash = t.line_bash()
if line_bash then
  t.lua(([[ ned.env.set("SHELL", %q) ]]):format(line_bash))
end
t.lua(([[
  ned.env.set("HOME", %q)
  ned.env.set("XDG_CONFIG_HOME", %q)
  ned.env.set("XDG_DATA_HOME", %q)
  ned.env.set("LANG", "C.UTF-8")
]]):format(home, home .. "/.config", home .. "/.local/share"))
t.lua [[ ned.option.set("terminal.line_mode", false) ]]

local function runs(keys)
  return t.lua(([[
    local found = ned.keymap.lookup(%q)
    return found.cmd or (found.prefix and "prefix") or (found.undefined and "undefined") or "?"
  ]]):format(keys))
end

local function newest()
  return t.lua [[ local all = ned.terminal.list() return all[#all]:buffer().name ]]
end

local function clear_line()
  t.term.type "<end> M-m C-u"
  t.proc.run("sleep", "0.1")
end

local function edited(keys)
  t.keys(keys or "M-m i")
  local text
  for _ = 1, 100 do
    t.settle()
    text = t.lua [[ return ned.buffer.current():text() ]] or ""
    if text:find("^Edit input: ") then
      break
    end
    t.proc.run("sleep", "0.03")
  end
  t.ok(text:find("^Edit input: "), "the input prompt opened: " .. (t.echo() or ""))
  t.eq(t.lua [[ return ned.modal.current() ]], "insert", "the input prompt is in insert state")
  return (text:gsub("^Edit input: ", ""))
end

local long = "echo" .. string.rep(" a", 60) .. " END"

local function long_line_at_home(name)
  t.term.type((long:gsub(".", function(c) return c == " " and "SPC " or c .. " " end)))
  t.ok(t.term.wait_screen(name, "END", 10000), "the long line is typed")
  t.term.type "<home>"
  t.proc.run("sleep", "0.2")
end

local plain = t.lua(([[
  return ned.terminal.open { cmd = %s, name = "plain", placement = "window" }:buffer().name
]]):format(t.source(t.shell("$ "))))
t.ok(t.term.wait_screen(plain, "$", 10000), "sh runs")
t.eq(runs "M-m i", "terminal.edit_input")
t.keys "M-m i"
t.settle()
local refused = t.echo() or ""
t.ok(refused:find("OSC 133", 1, true) and refused:find("terminal.shell_integration", 1, true), refused)
t.keys "C-s"
t.eq(runs ".", "move.paragraph_backward", "without marks `.` stays the paragraph move")
t.keys "t"

local function newest_state()
  return t.lua [[ local all = ned.terminal.list() return all[#all]:state() ]]
end

local function marks_and_copy_state(name, win)
  local function modeline()
    return t.lua "return ned.modeline.format()" or ""
  end
  local function wait_modeline(shows, what)
    for _ = 1, 100 do
      if shows(modeline()) then
        return
      end
      t.proc.run("sleep", "0.05")
      t.settle()
    end
    t.ok(false, what .. ": " .. modeline())
  end
  t.term.type(win and "c m d SPC / c SPC e x i t SPC 1 RET" or "f a l s e RET")
  wait_modeline(function(line) return line:find("✗ 1", 1, true) end, "the exit mark")
  t.term.type(win and "c m d SPC / c SPC e x i t SPC 0 RET" or "t r u e RET")
  wait_modeline(function(line) return not line:find("✗", 1, true) end, "a command that succeeds clears it")

  t.term.type "e c h o SPC o u t RET"
  t.ok(t.term.wait_screen(name, "\nout\n", 10000))
  t.proc.run("sleep", "0.3")
  t.settle()
  t.keys "C-s"
  t.eq(newest_state(), "copy")
  t.keys "M-x"
  t.settle()
  t.eq(t.lua [[ return ned.modal.current() ]], "insert", "M-x from copy state opens in insert state")
  t.keys "C-g"
  t.settle()
  t.eq(newest_state(), "copy", "and the terminal stays in copy state")
  t.eq(runs ",", "terminal.prompt_next", "`,` jumps to the next prompt")
  t.eq(runs ".", "terminal.prompt_previous", "`.` to the previous one")
  t.eq(runs "#", "terminal.select_output", "`#` selects a command's output")
  t.eq(runs "$", "terminal.select_command")
  t.eq(runs "i", "move.right", "on the prompt line ned's `i` stays a motion")
  t.keys "."
  t.keys "."
  t.eq(runs "i", "move.right", "elsewhere `i` stays the normal state's")
  t.eq(runs "a", "move.down", "and so does `a`")
  t.keys "#"
  t.settle()
  local selected = t.lua [[
    local sel = ned.view.current():selections()[1]
    local a, b = math.min(sel.head, sel.mark or sel.head), math.max(sel.head, sel.mark or sel.head)
    return ned.buffer.current():text(a, b)
  ]]
  t.eq(((selected or ""):gsub("%s+$", "")), "out", "`#` selected the output of echo out")
  t.keys "t"
  t.term.type "e c h o SPC c o p y"
  t.ok(t.term.wait_screen(name, "echo copy", 10000))
  t.keys "C-s"
  t.proc.run("sleep", "0.2")
  t.settle()
  t.lua [[ ned.option.set("terminal.line_mode", true) ]]
  t.eq(edited "t", "echo copy")
  t.lua [[ ned.option.set("terminal.line_mode", false) ]]
  t.type " again"
  t.keys "RET"
  -- The shell can echo the edited command before it confirms the line. Wait for its output.
  t.ok(t.term.wait_screen(name, win and "\ncopy\nagain\n" or "\ncopy again\n", 10000),
    "the line ran, typed into at once: " .. (t.term.screen(name) or ""))
  t.eq(newest_state(), "char", "running it went back to char state")
end

if t.windows then
  local prompt = t.windows_user_shell()
  t.keys "M-m e t"
  local ps = newest()
  t.ok(ps ~= plain, "a new terminal: " .. ps)
  t.ok(t.term.wait_screen(ps, prompt, 60000), "PowerShell shows its prompt: " .. (t.term.screen(ps) or ""))
  t.term.type "e c h o SPC h i"
  t.ok(t.term.wait_screen(ps, "echo hi", 10000), "the line is typed")
  t.eq(edited(), "echo hi", "the prompt holds the shell's input")
  t.type " ps"
  t.keys "RET"
  t.ok(t.term.wait_screen(ps, "\nhi\nps\n", 10000), "RET ran the edited line: " .. (t.term.screen(ps) or ""))
  marks_and_copy_state(ps, true)
  return
end

if line_bash then
  t.keys "M-m e t"
  local bash = newest()
  t.ok(bash ~= plain, "a new terminal: " .. bash)
  t.ok(t.term.wait_screen(bash, "$", 10000), "bash shows its prompt")
  t.term.type "e c h o SPC h i"
  t.ok(t.term.wait_screen(bash, "echo hi", 10000), "the line is typed")
  t.eq(edited(), "echo hi", "the prompt holds the shell's input, after the wide glyph")
  t.type "; echo ED$((40+2))"
  t.keys "RET"
  t.ok(t.term.wait_screen(bash, "ED42", 10000), "RET ran the edited line")
  t.ok(not t.term.wait_screen(bash, "echo hiecho", 100), "the old line was cleared first")
  t.eq(edited(), "")
  t.type " echo private-example"
  t.keys "RET"
  t.ok(t.term.wait_screen(bash, "\nprivate-example\n", 10000), "the leading-space command ran")
  local history = t.lua [[ return table.concat(ned.history.get("shell-command"), "|") ]]
  t.ok(history:find("echo hi", 1, true), "the ordinary command is shared")
  t.ok(not history:find("private-example", 1, true), "Bash's excluded line stays out of shared history")

  t.term.type "e c h o SPC k e p t"
  t.ok(t.term.wait_screen(bash, "echo kept", 10000))
  t.eq(edited(), "echo kept")
  t.keys "C-g"
  t.settle()
  t.term.type "RET"
  t.ok(t.term.wait_screen(bash, "echo kept\nkept", 10000), "the line ran as typed")

  long_line_at_home(bash)
  t.eq(edited(), long, "the whole wrapped line")
  t.keys "C-g"
  t.settle()
  clear_line()
  marks_and_copy_state(bash)
end

t.lua(([[ ned.env.set("SHELL", %q) ]]):format(t.which "zsh"))
t.keys "M-m e t"
local zsh = newest()
t.ok(t.term.wait_screen(zsh, "[RIGHT]", 10000), "zsh shows its prompts")
t.term.type "e c h o SPC h i"
t.ok(t.term.wait_screen(zsh, "echo hi", 10000))
t.eq(edited(), "echo hi", "the right prompt is not part of the line")
t.type " zsh"
t.keys "RET"
t.ok(t.term.wait_screen(zsh, "\nhi zsh\n", 10000), "RET ran the edited line")
t.ok(not t.term.wait_screen(zsh, "echo hiecho", 100), "in place of the old one")
long_line_at_home(zsh)
t.eq(edited(), long, "the whole wrapped line")
t.keys "C-g"
t.settle()
if not line_bash then
  clear_line()
  marks_and_copy_state(zsh)
end
