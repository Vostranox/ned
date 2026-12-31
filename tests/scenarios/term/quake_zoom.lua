-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: term, proc
-- The quake terminal follows its project and each tab retains its own zoom.

local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then
  print("term/quake_zoom: this build has no terminal engine")
  return
end
t.file("repo/.project", "")
t.tmp()
local prompt = "$"
if t.windows then
  prompt = t.windows_user_shell()
else
  local home = (t.file("home/.bashrc", "PS1='$ '\n"):gsub("/%.bashrc$", ""))
  t.lua(([[ ned.env.set("SHELL", %q) ]]):format(t.which "bash"))
  t.lua(([[
    ned.env.set("HOME", %q)
  ]]):format(home))
end
t.lua [[ ned.option.set("terminal.line_mode", false) ]]
t.open(t.file("repo/a.txt", "x\n"))

local function current()
  return t.lua [[ return ned.buffer.current().name ]]
end

t.keys "SPC h q"
t.settle()
local quake = current()
t.ok(quake:find("/quake", 1, true), "the quake terminal is selected: " .. quake)
t.ok(t.term.wait_screen(quake, prompt, 10000), "its shell runs")
t.eq(t.lua [[ return #ned.window.list() ]], 2, "beside the file's window")
t.keys "M-m h q"
t.settle()
t.eq(current(), "a.txt", "toggled again it hides")
t.eq(t.lua [[ return #ned.window.list() ]], 1)
t.keys "SPC h q"
t.settle()
t.eq(current(), quake, "the same terminal comes back")
t.eq(t.lua [[ return #ned.terminal.list() ]], 1, "and no other started")

t.term.type "c d SPC . . / t m p RET"
t.ok(t.term.wait_screen(quake, t.windows and "\\tmp>" or "cd ../tmp\n$", 10000), "the shell is in tmp")
t.proc.run("sleep", "0.3")
t.settle()
t.keys "M-m h q"
t.settle()
t.eq(current(), "a.txt", "toggled after the cd it hides")
t.eq(t.lua [[ return #ned.terminal.list() ]], 1, "and started no other")
t.keys "SPC h q"
t.settle()
t.eq(current(), quake, "the project's quake terminal comes back")

t.keys "M-m h q"
t.settle()
t.lua(([[ ned.window.current():set_buffer(ned.buffer.get(%q)) ]]):format(quake))
t.eq(current(), quake, "the terminal is now in the main window")
t.keys "M-m h q"
t.settle()
t.eq(current(), "a.txt", "hiding a quake in the last main window brings the file back")
t.eq(t.lua [[ return #ned.window.list() ]], 1)

t.keys "M-x window.split_right RET"
t.settle()
t.open(t.file("repo/b.txt", "y\n"))
for _, action in ipairs { "hide", "exit", "kill" } do
  t.keys "SPC h q"
  t.settle()
  local name = current()
  t.ok(t.term.wait_screen(name, prompt, 10000))
  t.keys "M-m h w"
  t.settle()
  t.eq(t.lua [[ return #ned.window.list() ]], action == "kill" and 2 or 1)
  if action == "hide" then
    t.keys "M-m h q"
  elseif action == "exit" then
    t.lua [[
      zoomed = ned.window.current()
      ned.spawn(function() ned.command.run("dir.side") end)
    ]]
    t.settle()
    t.lua [[ tree = assert(ned.window.side("left")); zoomed:select() ]]
    t.term.type "e x i t RET"
  else
    t.lua [[ ned.spawn(function() ned.command.run("dir.side") end) ]]
    t.settle()
    t.eq(t.lua [[ return ned.window.side("left") == nil ]], true)
    t.lua [[ ned.spawn(function() ned.command.run("buffer.kill_current") end) ]]
  end
  local count = action == "exit" and 3 or 2
  for _ = 1, 500 do
    t.settle()
    if t.lua [[ return #ned.window.list() ]] == count then break end
    t.proc.run("sleep", "0.02")
  end
  t.eq(t.lua [[ return #ned.window.list() ]], count, action .. " restores the layout")
  if action == "exit" then
    t.ok(t.lua [[ return ned.window.side("left") == tree ]], "the new tree stays open")
  end
  t.eq(t.lua [[
    local names = {}
    for _, w in ipairs(ned.window.list()) do
      if w ~= ned.window.side("left") then names[#names + 1] = w.buffer.name end
    end
    table.sort(names)
    return table.concat(names, ",")
  ]], "a.txt,b.txt", action .. " restores both files")
end
t.lua [[ ned.window.delete_others() ]]
local name = t.lua(([[
  return ned.terminal.open { cmd = %s, name = "z", placement = "window" }:buffer().name
]]):format(t.source(t.shell("$ "))))
t.ok(t.term.wait_screen(name, "$", 10000))
t.keys "M-m h s"
t.settle()
t.eq(t.lua [[ return #ned.window.list() ]], 2, "M-m h s split it")
t.keys "M-m h w"
t.settle()
t.eq(t.lua [[ return #ned.window.list() ]], 1, "M-m h w zooms")
t.keys "M-m h w"
t.settle()
t.eq(t.lua [[ return #ned.window.list() ]], 2, "and back")

t.keys "M-m h w"
t.settle()
local first = t.lua [[ return ned.tab.current().index ]]
t.keys "M-m e t"
t.settle()
t.ok(t.term.wait_screen(current(), prompt, 10000), "a terminal in a new tab")
t.keys "M-m h s"
t.settle()
t.keys "M-m h w"
t.settle()
t.eq(t.lua [[ return #ned.window.list() ]], 1, "the new tab's window is zoomed")
t.lua(([[ ned.tab.select(%d) ]]):format(first))
t.settle()
t.keys "M-m h w"
t.settle()
t.eq(t.lua [[ return #ned.window.list() ]], 2, "the first tab's zoom comes back")
