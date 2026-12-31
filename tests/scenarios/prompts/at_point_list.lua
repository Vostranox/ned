-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- A child completion list edits the word at point and restores the parent prompt on cancellation.

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.prompt.layout = "list" ]]
t.file(".project", "")
t.file("src/main.rs", "fn main() {}\n")
t.file("src/lib.rs", "\n")
t.file("src/sub/deep.rs", "\n")
t.open(t.file("notes.txt", "n\n"))
-- Windows recognizes executables by extension.
local exe = t.lua [[ return ned.os ]] == "windows" and ".exe" or ""
local programs = {}
for _, name in ipairs { "cargo", "cargo-fmt", "cat", "echo" } do
  programs[#programs + 1] = t.file("bin/" .. name .. exe, "#!/bin/sh\n")
end
if exe == "" then
  t.eq(t.proc.run("chmod", "+x", (table.unpack or unpack)(programs)).code, 0)
end
local bin = programs[1]:match("^(.*)/[^/]*$")
t.lua(string.format([[ ned.env.set("PATH", %q) ]], bin))

local function input()
  return t.lua [[
    local b = ned.buffer.get("Minibuf-1")
    return b and b:text():match("^Compile %b(): (.*)$")
  ]]
end

local function session(field)
  return t.lua(string.format("local s = ned.picker.session() return s and s.%s", field))
end

local function rows()
  local out = {}
  for line in (t.buffer("completions") or ""):gmatch("[^\n]+") do
    out[#out + 1] = (line:gsub("%s+", " "):gsub(" $", ""))
  end
  return out
end

local function child_open()
  return t.lua [[ return ned.buffer.get("Minibuf-2") ~= nil ]]
end

local function compile_prompt()
  t.keys "M-x"
  t.type "compile.here"
  t.keys "RET"
  t.settle()
end

compile_prompt()
t.type "car build"
t.keys "<left> <left> <left> <left> <left> <left>"
t.keys "TAB"
t.settle()
t.ok(child_open(), "TAB opened the child prompt")
t.ok(t.screen():find("\ncar [^\n]* Compile %([^\n]* › Complete"), "under the compile prompt, the word as its input")
t.eq(session "input", "car")
local listed = table.concat(rows(), ",")
t.ok(listed:find("cargo" .. exe .. " program", 1, true), "cargo among the programs, with its kind: " .. listed)
t.ok(not listed:find("echo", 1, true), "what the word does not match is left out")
t.type " f"
t.settle()
t.eq(table.concat(rows(), ","), "cargo-fmt" .. exe .. " program", "typing filters, orderless")
t.keys "DEL DEL"
t.settle()
for i, row in ipairs(rows()) do
  if row:match("^%S+") == "cargo" .. exe and i > 1 then
    t.keys(string.rep("<down> ", i - 1))
    t.settle()
  end
end
t.eq(session "current", "cargo" .. exe)
t.keys "RET"
t.settle()
t.ok(not child_open(), "RET returned to the compile prompt")
t.eq(input(), "cargo" .. exe .. " build", "the word replaced, the rest of the input kept")
t.keys "C-g"
t.settle()

compile_prompt()
t.type "cat src/"
t.keys "TAB"
t.settle()
t.ok(child_open(), "several files open the child")
listed = table.concat(rows(), ",")
t.ok(listed:find("main.rs %-rw"), "a file with its modes, size and age: " .. listed)
t.ok(listed:find("sub/ d", 1, true), "a directory with its `/` and modes: " .. listed)
t.type "sub"
t.settle()
t.keys "TAB"
t.settle()
t.ok(not child_open(), "TAB answered as RET does")
t.eq(input(), "cat src/sub/", "a directory keeps its `/` and gets no blank")
t.keys "TAB"
t.settle()
t.ok(not child_open(), "a sole match needs no child")
t.eq(input(), "cat src/sub/deep.rs ", "inserted at once, a file name ending in a blank")

t.keys "C-g"
t.settle()
compile_prompt()
t.type "cat src/"
t.settle()
local before = input()
t.keys "TAB"
t.settle()
t.ok(child_open())
t.keys "C-g"
t.settle()
t.ok(not child_open(), "C-g closed the child")
t.eq(input(), before, "the compile prompt as it was")
t.ok(t.echo() ~= "Cancelled", "quietly")
t.keys "C-g"
