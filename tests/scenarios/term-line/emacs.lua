-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term, api

local t = ned.test
t.scheme "emacs"
t.eq(t.lua [[ return ned.opt.terminal.line_mode ]], true, "line mode is on by default")
if t.term.engine() ~= "ghostty" then return end

t.file(".project", "")
local prompt = "ready>"
if t.windows then
  prompt = t.windows_user_shell()
else
  local shell = t.line_bash() or t.optional("zsh")
  if not shell then return end
  local home = t.file("home/.bashrc", "PS1='ready> '\n"):match("^(.*)/%.bashrc$")
  t.file("home/.zshrc", "PROMPT='ready> '\n")
  t.lua(([[ ned.env.set("HOME", %q); ned.env.set("SHELL", %q) ]]):format(home, shell))
end

t.keys "M-x terminal.new_here RET"
t.settle()
local name = t.lua [[ return ned.buffer.current().name ]]
t.ok(t.term.wait_screen(name, prompt, 60000), "the shell prompts")
t.term.watch_output(name)
t.term.type "e c h o SPC a c"
t.ok(t.term.wait_screen(name, "echo ac", 10000), "the shell shows the draft")
t.ok(t.term.wait_fitted(name, 10000), "the editor has the draft")

local copy = t.documented_key("terminal-input", "terminal.copy_mode")
t.keys(copy)
t.eq(t.lua [[ return ned.modal.current() ]], "copy")
t.eq(t.lua [[ return ned.keymap.lookup("ESC").cmd ]], "terminal.copy_escape")
t.keys "C-g"
t.eq(t.lua [[ return ned.modal.current() ]], "char")
t.keys(copy .. " C-b")
for _, key in ipairs { "s", "?" } do
  t.eq(t.lua(([[ return ned.keymap.lookup(%q).cmd ]]):format(key)), "terminal.edit_input", key)
end
t.keys "t"
t.ok(t.api.wait_screen("Edit input", 10000), t.screen())
t.type "b"
t.keys "RET"
local next_prompt = t.windows and "PS " or prompt
t.ok(t.term.wait_screen(name, "\nabc\n" .. next_prompt, 10000), "the shell ran the edit at the copy cursor")
t.eq(t.lua [[ return ned.modal.current() ]], "char")

t.keys(copy .. " M-< t")
t.eq(t.lua [[ return ned.modal.current() ]], "char", "from earlier output, t returns to typing")
t.lua [[ ned.opt.terminal.line_mode = false ]]
t.keys(copy .. " t")
t.eq(t.lua [[ return ned.modal.current() ]], "char", "with line mode off, t returns to typing at the prompt")
