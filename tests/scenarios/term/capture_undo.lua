-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Undo reverses edits to a terminal capture and can restore the previous capture.

local t = ned.test
t.scheme "ned-adv360"
if t.term.engine() ~= "ghostty" then
  print("term/capture_undo: this build has no terminal engine")
  return
end

local capture = "term-capture: cap"
local name = t.lua(([[
  return ned.terminal.open {
    cmd = %s, name = "cap",
    placement = "window",
  }:buffer().name
]]):format(t.source(t.script("printf hello; read x; printf ' world'; exec sleep 60",
  [==[[Console]::Write('hello'); [void][Console]::ReadLine(); [Console]::Write(' world'); Start-Sleep 60]==]))))
t.ok(t.term.wait_screen(name, "hello", 10000), "the program printed")

local function select_window_of(buffer)
  t.lua(([[
    for _, w in ipairs(ned.window.list()) do
      if w.buffer.name == %q then w:select() end
    end
  ]]):format(buffer))
end

local function capture_holding(text)
  select_window_of(name)
  t.keys "M-m a a"
  for _ = 1, 500 do
    if (t.buffer(capture) or ""):find(text, 1, true) then
      return
    end
    t.term.wait_screen(name, "never shown", 10)
  end
  error("no capture holding " .. text)
end

local function captured()
  return t.buffer(capture) or ""
end

capture_holding "hello"
local first = captured()
select_window_of(capture)
t.keys "t"
t.type "X"
t.keys "ESC"
t.ok(captured():find("X", 1, true), "typed into the capture")
t.keys "b"
t.eq(captured(), first, "undo takes the typing back")

select_window_of(name)
t.keys "RET"
t.ok(t.term.wait_screen(name, "world", 10000), "the program printed more")
capture_holding "world"
select_window_of(capture)
t.keys "b"
t.eq(captured(), first, "undo brings the first capture back")

local path = t.tmp() .. "/notes.txt"
t.lua(([[ ned.spawn(function() ned.command.run("file.write", { %q }) end) ]]):format(path))
t.settle()
t.eq(t.lua [[ return ned.buffer.current().path ]], path)
local notes = "my notes\n" .. t.buffer("notes.txt")
t.lua [[ ned.buffer.current():insert(0, "my notes\n") ]]
capture_holding "world"
t.expect_text("notes.txt", notes)

-- Adopt a writable tool buffer as notes. Relabelling it must keep those edits recoverable.
select_window_of(capture)
t.lua [[
  ned.opt.session.save_scratch = true
  ned.buffer.current().role = "scratch"
  ned.modal.enter("insert")
]]
t.type "notes"
t.keys "M-x buffer.kill_current RET"
t.ok(t.screen():find("modified; kill anyway?", 1, true), t.screen())
t.keys "n"
t.lua [[ ned.buffer.current().role = "tool" ]]
t.eq(t.lua [[
  for _, b in ipairs(ned.session.capture().buffers) do
    if b.name == "term-capture: cap" and b.kind == "scratch" then return b.data.text end
  end
]], captured())
