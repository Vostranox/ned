-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc
-- Exported grep rows preserve paths with spaces and byte columns after multibyte characters.

local t = ned.test
t.area_keys()
t.lua [[ ned.keys.set("prompt", "<f7>", "prompt.export") ]]
t.resize(100, 28)
t.file(".project", "")
t.file("graphics/api/main file.c", "  éneedle\n  needle again\n")
t.file("notes.txt", "")
t.lua [[ ned.opt.prompt.layout = "list" ]]

local function export(input)
  t.keys "M-x grep.project RET"
  t.settle()
  t.type(input)
  t.advance(300)
  t.settle()
  t.proc.wait_idle(5000)
  t.settle()
  t.keys "<f7>"
  t.settle()
end

local function check(input)
  t.open "notes.txt"
  export(input)
  local screen = t.screen()
  local _, headers = screen:gsub("graphics/api/main file%.c", "")
  t.eq(headers, 1, screen)
  t.ok(screen:find("graphics/api/main file.c  2 matches", 1, true), screen)
  t.ok(screen:find("1:5  éneedle", 1, true), screen)
  t.ok(screen:find("2:3  needle again", 1, true), screen)
  t.eq(t.lua [[
    local b = ned.buffer.current()
    local painted = {}
    for _, d in ipairs(ned.decor.namespace("grep"):get(b)) do
      painted[#painted + 1] = b:text(d.from, d.to)
    end
    return table.concat(painted, ",")
  ]], "needle,needle")
  t.keys "RET"
  t.settle()
  t.eq(t.lua [[return ned.buffer.current().name]], "main file.c")
  t.eq(t.lua [[return ned.view.current():selections()[1].head]], 4)
end

check("needle")
local rg = t.optional "rg"
if rg then
  if t.windows then
    t.lua [[ ned.opt.grep.flags = { "--path-separator", "\\\\" } ]]
  end
  check("needle -C 0")
  check("needle --json")
  t.open "notes.txt"
  export("needle again -C 1")
  local rows = t.lua [[ return ned.buffer.current():text() ]]
  t.ok(rows:find("1 match in 1 file", 1, true) and rows:find("main file.c:1-  éneedle", 1, true), rows)
  t.keys "M-g n"
  t.settle()
  t.eq(t.lua [[ return ned.view.current():selections()[1].head ]], #"  éneedle\n  ", "first word in bytes")
  t.open "notes.txt"
  export("needle -c")
  t.ok(t.lua [[ return ned.buffer.current():text():find("main file.c:2", 1, true) ~= nil ]], t.screen())
  t.open "notes.txt"
  export("needle --files-without-match")
  t.ok(t.lua [[ return ned.buffer.current():text():find("notes.txt", 1, true) ~= nil ]], t.screen())

  -- A branch switch can swap two sections without moving either matching line.
  local config = t.file("config.ini", "[a]\nenabled=false\n[b]\nenabled=false\n")
  t.open "notes.txt"
  export("enabled -C 1")
  t.eq(t.lua "return ned.buffer.get('config.ini') == nil", true, "the source has no live anchors")
  t.keys "M-a"
  t.lua [[
    local b = ned.buffer.current()
    local at = assert(b:text():find("config.ini:2:enabled=false", 1, true))
    b:insert(at + #"config.ini:2:" - 1, "edited ")
  ]]
  local swapped = "[b]\nenabled=false\n[a]\nenabled=false\n"
  t.file("config.ini", swapped)
  t.keys "C-c C-c"
  t.settle()
  t.expect_echo "Applied 0 edits, 1 refused"
  local f = assert(io.open(config, "rb"))
  t.eq(f:read("a"), swapped)
  f:close()
end

local disk = t.file("two.txt", "TODO\nTODO\n")
t.open(disk)
t.lua [[ ned.buffer.current():insert(0, "heading\n") ]]

local function edit_line_two(message, expected)
  t.keys "M-a"
  t.lua [[
    local b = ned.buffer.current()
    local at = assert(b:text():find("two.txt:2:TODO", 1, true))
    b:insert(at + #"two.txt:2:" - 1, "edited ")
  ]]
  t.keys "C-c C-c"
  t.settle()
  t.expect_echo(message)
  local ok, err = t.config(([[local f = assert(io.open(%q, "rb")); saved = f:read("a"); f:close()]]):format(disk))
  t.ok(ok, err)
  t.eq(t.lua [[ return saved ]], expected)
end

if rg then
  -- External rg searches disk. Its second hit moved to line three in the editor.
  export("TODO -w")
  t.keys "<down> RET"
  t.settle()
  t.eq(t.lua [[ return ned.view.current():selections()[1].head ]], #"heading\nTODO\n")
  t.keys "M-x popup.select RET"
  t.settle()
  edit_line_two("Applied 0 edits, 1 refused", "TODO\nTODO\n")
  t.expect_text("two.txt", "heading\nTODO\nTODO\n")
  t.keys "q"
  t.settle()
  if t.windows then t.lua [[ ned.opt.grep.flags = {} ]] end
end

-- Built-in grep sees the unsaved heading. Its first hit stays on line two
-- even when the other identical hit moves after export.
export("TODO")
t.lua [[ ned.buffer.get("two.txt"):insert(#"heading\nTODO\n", "note\n") ]]
edit_line_two("Applied 1 edits", "heading\nedited TODO\nnote\nTODO\n")
