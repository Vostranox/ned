-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term, proc

-- Keep the exact input across continuation prompts, including spaces in here-documents.
local t = ned.test
t.scheme "emacs"
if t.windows or t.term.engine() ~= "ghostty" then return end
t.resize(140, 30)
t.lua [[ ned.option.set("terminal.line_mode", false) ]]

local home = t.file("home/.bashrc", "PS1='ready> '; PS2='more> '\n"):gsub("/%.bashrc$", "")
t.file("home/.zshrc", "PROMPT='ready> '; PS2='more> '\n")
t.lua(([[ ned.env.set("HOME", %q) ]]):format(home))

local function wait_for(ready)
  for _ = 1, 500 do
    t.settle()
    if ready() then return end
    t.proc.run("sleep", "0.02")
  end
  error(t.screen() .. "\n" .. (t.echo() or ""))
end

local function replay(shell, label, lines, output, expected)
  local file = t.file(label .. "/runs", "")
  t.open(t.file(label .. "/work.txt", ""))
  t.lua(([[ ned.env.set("SHELL", %q) ]]):format(shell))
  -- The interactive command waits for the shell integration scripts before starting the shell.
  t.keys "M-x terminal.new_here RET"
  wait_for(function() return t.lua [[ return ned.mode.current() == "terminal" ]] end)
  local name = t.lua [[ return ned.buffer.current().name ]]
  t.ok(t.term.wait_screen(name, "ready>", 10000))
  for i, line in ipairs(lines) do
    if line ~= "" then t.type(line) end
    t.keys "RET"
    if i < #lines then
      wait_for(function()
        local _, prompts = (t.term.screen(name) or ""):gsub("more>", "")
        return prompts >= i
      end)
    end
  end
  t.ok(t.term.wait_screen(name, output .. "\nready>", 10000), t.term.screen(name))
  t.keys "M-m [ M-x terminal.to_compile RET"
  wait_for(function()
    return t.lua [[ return ned.buffer.current().name:find("^compile: ") ~= nil ]]
  end)
  t.keys "g"
  wait_for(function()
    return t.lua [[ return ned.buffer.current().name:find("^Minibuf") ~= nil ]]
  end)
  if label == "heredoc" then
    t.ok(t.buffer("Minibuf-1"):find(table.concat(lines, "\n"), 1, true), "the exact here-document is offered")
  end
  t.keys "RET"
  wait_for(function()
    local f = assert(io.open(file, "r"))
    local runs = f:read("a")
    f:close()
    return runs == expected .. expected
  end)
end

for _, shell in ipairs { "bash", "zsh" } do
  if shell == "bash" or t.optional(shell) then
    replay(shell, shell, { "for i in 1 2", "do echo n$i; echo n$i >> runs", "", "done" }, "\nn1\nn2", "n1\nn2\n")
  end
end

replay("bash", "heredoc", { "cat <<'EOF' | tee -a runs", "EOF ", ">notes.txt", "EOF" },
  "\n>notes.txt", "EOF \n>notes.txt\n")

-- The shell can print an expansion even if it omits the entry or cannot report it.
for _, case in ipairs {
  { "filtered", "HISTCONTROL=ignoreboth" },
  { "unavailable", "HISTCONTROL= HISTIGNORE=; enable -n fc history" },
} do
  t.file("home/.bashrc", "PS1='ready> '; " .. case[2] .. "\n")
  local events = t.file(case[1] .. "/events", "")
  t.open(t.file(case[1] .. "/work.txt", ""))
  t.keys "M-x terminal.new_here RET"
  wait_for(function() return t.lua [[ return ned.mode.current() == "terminal" ]] end)
  local name = t.lua [[ return ned.buffer.current().name ]]
  t.ok(t.term.wait_screen(name, "ready>", 10000))
  local function records()
    local f = assert(io.open(events, "r"))
    local text = f:read("a")
    f:close()
    return text
  end
  for i, command in ipairs { "echo ready | tee -a events", "!!" } do
    t.type(command)
    t.keys "RET"
    wait_for(function()
      local _, count = (t.term.screen(name) or ""):gsub("ready\nready>", "")
      return count == i and records() == ("ready\n"):rep(i)
    end)
  end
  t.ok(not t.term.screen(name):find("not a shell builtin", 1, true), "a missing history built-in stays silent")
  t.keys "M-m [ M-x terminal.to_compile RET"
  wait_for(function() return (t.echo() or ""):find("did not mark a complete command line", 1, true) end)
  t.eq(records(), "ready\nready\n")
end
