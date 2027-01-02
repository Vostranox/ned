-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: term, proc, api
-- Vim triggers passthrough until the user overrides it or Vim exits.

local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then
  print("term-states/passthrough: this build has no terminal engine")
  return
end
t.file(".project", "")
local out = t.file("got", "")
local ready = t.file("ready", "")
local vimrc = t.file("vimrc", ([[
nnoremap <C-d> :call writefile(["C-d"], %q)<CR>
autocmd VimEnter * call writefile(["ready"], %q)
]]):format(out, ready))
local name = t.lua(([[
  return ned.terminal.open { cmd = %s, name = "sh", placement = "window" }:buffer().name
]]):format(t.source(t.shell("$ "))))
t.ok(t.term.wait_screen(name, "$", 10000), "sh runs")

local function state()
  return t.lua [[ return ned.terminal.list()[1]:state() ]]
end

local function wait_state(want, what)
  for _ = 1, 500 do
    t.settle()
    if state() == want then
      return
    end
    t.proc.run("sleep", "0.02")
  end
  error("timed out waiting for " .. what .. " (" .. tostring(state()) .. ")")
end

local function wait_vim(what)
  -- The foreground process can change before Vim reads its mappings and sets raw mode.
  wait_state("passthrough", what)
  t.eq(t.term.wait_bytes(ready, "ready\n", 10000), "ready\n", "Vim finished startup")
  t.file("ready", "")
end

local function modeline()
  return t.lua "return ned.modeline.format()" or ""
end

t.eq(state(), "char")
t.lua(([[ ned.terminal.list()[1]:send_text(%q) ]]):format("vim -N -u " .. vimrc))
t.keys "RET"
wait_vim("vim's passthrough")
t.ok(not (t.echo() or ""):find("Passthrough:", 1, true), "no keys on entry")
t.ok(modeline():find("vim", 1, true), "the mode line names the program: " .. modeline())
t.keys "C-d"
t.eq(t.term.wait_bytes(out, "C-d\n", 10000), "C-d\n", "C-d reached vim")

t.keys "<f12>"
t.eq(state(), "char", "F12 still toggles")
t.keys "ESC : q ! RET"
t.ok(t.term.wait_screen(name, "$", 10000), "the shell prompt returned after Vim")
t.eq(state(), "char", "a run taken out of passthrough stays out")

local again = "vim -N -u " .. vimrc
if not t.windows then
  again = again .. [=[; sh -c 'printf "\033]133;C\007next program"; read line'; printf '\033]133;A\007']=]
end
t.lua(([[ ned.terminal.list()[1]:send_text(%q) ]]):format(again))
t.keys "RET"
wait_vim("vim's second passthrough")
if not t.windows then
  t.lua [[ ned.opt.terminal.passthrough_programs = { "vim", "sh" } ]]
end
t.keys ": q ! RET"
if not t.windows then
  t.ok(t.api.wait_screen("P sh", 10000), "the mode line names the second program: " .. modeline())
  t.lua [[ ned.opt.terminal.passthrough_programs = { "vim" } ]]
  t.keys "RET"
end
wait_state("char", "the exit of vim")
t.ok(not modeline():find(" vim", 1, true), "the program's name went")

if not t.windows then
  t.file("producer", [[
echo $$ > producer.pid
echo pipeline-reader-"$1"
exec 1>&-
while [ ! -f "$1" ]; do sleep .02; done
]])
  t.term.watch_output(name)
  for _, release in ipairs({ "from-char", "from-copy" }) do
    local cmd = "sh producer " .. release .. " | vim -Nu NONE -n -i NONE -"
    t.lua(([[ ned.terminal.list()[1]:send_text(%q) ]]):format(cmd))
    t.keys "RET"
    -- The PTY can contain the text before the editor handles Vim's screen switch.
    -- Wait for this run's frame and a foreground sample while the producer is still alive.
    t.ok(t.term.wait_screen(name, "pipeline-reader-" .. release, 10000), "Vim has already read EOF")
    t.ok(t.term.wait_fitted(name, 10000), "the editor processed this Vim's output")
    t.advance(1100)
    t.eq(state(), "char", "the producer is still running")
    if release == "from-copy" then
      t.keys "C-s"
      t.eq(state(), "copy")
    end
    t.file(release, "")
    t.eq(t.proc.run("sh", "-c", [[
pid=$(cat producer.pid) || exit 1
while kill -0 "$pid" 2>/dev/null; do sleep .02; done
]]).code, 0, "the producer exited")
    t.advance(1100)
    t.settle()
    if release == "from-copy" then
      t.eq(state(), "copy", "foreground checks leave Copy mode alone")
      t.keys "C-g"
    end
    t.eq(state(), "passthrough", release .. ": the remaining Vim gets its keys without a redraw")
    t.keys "<f12> C-s C-g"
    t.advance(1100)
    t.eq(state(), "char", "leaving Copy and a later sample respect the override")
    t.keys ": q ! RET"
    t.ok(t.term.wait_screen(name, "$", 10000))
  end
end

t.keys "C-s"
t.settle()
t.eq(state(), "copy")
t.expect_echo(nil)
t.keys(t.windows and "t" or "C-g")
t.settle()
t.eq(state(), "char")

t.keys "M-m s a"
t.eq(t.lua "local s = ned.picker.session() return s and s.picker", "files", "M-m s a opens the project's files")
t.keys "C-g"
t.eq(state(), "char")
