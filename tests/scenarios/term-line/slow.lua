-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term, proc, api
-- Hold the real Readline widgets at separate barriers. Only the editor clock advances.

local t = ned.test
t.scheme "ned-adv360"
if t.windows or t.term.engine() ~= "ghostty" then return end
local bash = t.line_bash()
if not bash then return end

t.file(".project", "")
t.shell_scripts()
local runs = t.file("home/runs", "")
local step = t.file("home/step", "")
local home = t.file("home/.bashrc", [=[
  PS1='slow> '
  record() { printf '%s\n' "$*" >> "$HOME/runs"; printf 'ran %s\n' "$*"; }
  barrier() {
    printf %s "$1" > "$HOME/step"
    while [[ ! -f "$HOME/$1.go" ]]; do sleep 0.01; done
  }
  barrier startup
  report() {
    local mode
    IFS= read -r mode < "$HOME/mode"
    case $mode in
      drop) printf dropped > "$HOME/step"; return ;;
      history)
        __ned_write_input "$__ned_serial"
        barrier history
        printf '%s\nnul\nrecord shell\0\0\0' "$__ned_serial" > "$__ned_input.history"
        return ;;
      slow*) barrier "$mode" ;;
    esac
    __ned_report_input
  }
  change() {
    if [[ -s "$HOME/refuse" ]]; then
      printf '%s\nwrong\0\0' "$__ned_serial" > "$__ned_input"
      return
    fi
    __ned_set_input
  }
  widgets() {
    bind -x '"\e[983040u": report'
    bind -x '"\e[983044u": change'
    bind -x '"\C-i": record unexpected-tab'
  }
  PROMPT_COMMAND=widgets
]=]):match("^(.*)/%.bashrc$")

local function mode(name)
  t.file("home/mode", name .. "\n")
end
local function release(name)
  t.file("home/" .. name .. ".go", "")
end
local function stopped(name)
  t.eq(t.term.wait_bytes(step, name, 5000), name, "the shell reached " .. name)
  t.advance(3000)
end
local name
local function editor(text)
  t.ok(t.api.wait_screen(text, 5000), text .. " missing from " .. t.screen())
end
local function input(line, review)
  local want = (review and "Review unsent input: " or "Edit input: ") .. line
  for _ = 1, 500 do
    t.settle()
    if t.lua [[ return ned.buffer.current():text() ]] == want then return end
    t.term.wait_screen(name, "\0never", 10)
  end
  t.eq(t.lua [[ return ned.buffer.current():text() ]], want, t.screen())
end
local function check_runs(text)
  local output = "ran " .. text:match("([^\n]+)\n$") .. "\nslow>"
  t.ok(t.term.wait_screen(name, output, 5000), t.screen())
  t.eq(t.term.bytes(runs), text, "only the intended lines ran")
end

mode "normal"
t.lua(([[
  ned.env.set("HOME", %q)
  ned.env.set("SHELL", %q)
  ned.opt.terminal.line_mode = true
]]):format(home, bash))
name = t.lua [[
  _G.slow = ned.terminal.open { name = "slow", placement = "window" }
  return slow:buffer().name
]]
stopped "startup"
t.keys "M-m i"
t.advance(300)
editor "Waiting for the shell's command line"
release "startup"
input ""
t.keys "C-g"

-- The first press opens the editor. The second belongs to its insert state.
mode "slow1"
t.keys "M-m x t e"
stopped "slow1"
release "slow1"
input "e"
t.keys "C-g"
t.keys "M-m x"
t.keys "r e c o r d SPC a"
t.ok(t.term.wait_screen(name, "slow> record a", 5000), t.screen())
mode "slow2"
t.keys "M-m x t t RET"
stopped "slow2"
release "slow2"
check_runs "at\n"

-- ned has just stored 'record at'. Readline's newest entry differs.
mode "history"
t.keys "M-m i"
stopped "history"
input ""
t.type "record draft"
t.keys "M-p RET"
t.advance(300)
input "record draft"
t.eq(t.term.bytes(runs), "at\n")
release "history"
check_runs "at\nshell\n"

-- Cancelling a missing report keeps typing from both sides of the wait together.
-- The queued Enter must not reach the shell, even if the suffix is a command.
mode "drop"
t.keys "M-m i #"
stopped "dropped"
t.keys "r e c o r d S-SPC b RET"
t.keys "C-g"
mode "normal"
t.keys "M-m i"
input ""
t.keys "M-n"
input "#record b"
t.eq(t.term.bytes(runs), "at\nshell\n")
t.keys "C-g"

-- With no early keys, new typing still supersedes a slow report.
mode "slow3"
t.keys "M-m i"
stopped "slow3"
t.keys "r e c o r d SPC z"
release "slow3"
t.ok(t.term.wait_screen(name, "slow> record z", 5000), t.screen())
mode "normal"
t.keys "M-m i"
input "record z"

-- Enter is queued in the core while the prompt's close reclaims the keyboard.
t.type "b"
t.ok(t.term.wait_screen(name, "slow> record zb", 5000), t.screen())
t.file("home/refuse", "yes")
t.keys "C-g RET"
editor "The shell did not confirm the edit"
t.term.type "RET"
t.keys "M-m i"
input("record z", true)
t.eq(t.term.bytes(runs), "at\nshell\n")

-- Neither a failed completion nor a failed submit may lose the final suffix.
t.type "bc"
t.keys "<left> TAB S-SPC RET"
editor "The shell did not confirm the edit"
t.keys "M-m i"
input("record zb c", true)
t.type "X"
t.keys "RET RET"
editor "The shell did not confirm the edit"
t.keys "M-m i"
input("record zb Xc", true)
t.eq(t.term.bytes(runs), "at\nshell\n")

-- Fresh shell input wins. The unsent edit is still available by explicit recall.
t.keys "RET"
editor "The shell did not confirm the edit"
t.keys "q"
t.ok(t.term.wait_screen(name, "slow> record zbq", 5000), t.screen())
t.keys "M-m i"
input "record zbq"
t.file("home/refuse", "")
t.keys "M-n"
input "record zb Xc"
t.keys "RET"
check_runs "at\nshell\nzb Xc\n"
