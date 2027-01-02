-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox
-- ext: git, proc, watch

-- Without a language server, completion and navigation share definitions from the project index.

local t = ned.test
t.scheme "ned-adv360"
t.lua 'ned.opt.symbol.show = "buffer"'

local function wait_for(ready, what)
  for _ = 1, 1000 do
    t.settle()
    local got = ready()
    if got then
      return got
    end
    t.proc.run("sleep", "0.02")
  end
  error(("timed out waiting for %s\n%s\n%s"):format(what, t.screen(), t.buffer("Messages") or ""))
end

local function popup()
  local out = {}
  for line in (t.buffer("completion-popup") or ""):gmatch("[^\n]+") do
    local row = line:match("^%s*(.-)%s*$")
    if row ~= "" then
      out[#out + 1] = row
    end
  end
  return table.concat(out, ",")
end

local main = t.file("proj/main.c", [[
#include "util.h"

int main(void) {
    int scale_total = 2;
    scale_items(scale_total);
    
    return 0;
}
]])
t.file("proj/util.h", "void scale_items(int n);\n")
t.file("proj/util.c", "#include \"util.h\"\n\nvoid scale_items(int n) {\n    (void)n;\n}\n")
local dir = main:match("^(.*)/main%.c$")
t.proc.run("git", "-C", dir, "init", "-q")
t.open(main)
t.lua [[ ned.spawn(function() ned.command.run("index.git_files") end) ]]
wait_for(function()
  return (t.buffer("Messages") or ""):find("Indexed 3 files of Project proj", 1, true)
end, "the index")

local function at(text, offset)
  local start = t.lua("return ned.buffer.current():text()"):find(text, 1, true)
  t.lua(("ned.view.current():set_selections({ %d })"):format(start - 1 + (offset or #text)))
end

t.lua [[
  local b = ned.buffer.current()
  local at = b:pos({ line = 5, col = 4 })
  b:insert(at, "scale_i")
  ned.view.current():set_selections({ at + 7 })
]]
t.keys "C-f"
wait_for(function()
  return popup():find("scale_items", 1, true)
end, "the indexed name in the popup")
t.keys "C-g"
t.lua [[
  local b = ned.buffer.current()
  local at = b:pos({ line = 5, col = 4 })
  b:delete(at, at + 7)
]]

t.keys "M-x symbol.pick_project RET"
t.type "scale_items"
t.ok((t.buffer("Minibuf-1") or ""):find("^Go to item %(1 buffer, 2 files, Project proj%): "), t.screen())
t.ok(t.screen():find("Go to item (", 1, true), t.screen())
wait_for(function()
  return t.screen():find("preview: util.c", 1, true)
end, "util.c's definition previewed")
t.keys "RET"
wait_for(function()
  return t.lua "return ned.buffer.current().name" == "util.c"
end, "the jump to util.c")
t.open(main)

at("util.h", 2)
t.keys "M-."
wait_for(function()
  return (t.buffer("Minibuf-1") or ""):find("^Find file: ")
end, "the Find file prompt")
t.ok((t.buffer("Minibuf-1") or ""):find("util.h", 1, true), t.buffer("Minibuf-1") or "")
t.keys "RET"
wait_for(function()
  return t.lua "return ned.buffer.current().name" == "util.h"
end, "util.h's visit")
t.open(main)

at("scale_items(scale_total)", 3)
t.lua 'ned.opt.symbol.show = "picker"'
t.keys "M-."
wait_for(function()
  return t.lua "return ned.picker.session() ~= nil"
end, "the indexed definitions")
t.eq(t.lua "return ned.picker.session().layout", "float", "multiple definitions float by default")
t.keys "C-g"
t.settle()

t.inline_prompts()
t.keys "M-/"
wait_for(function()
  return (t.buffer("Minibuf-1") or ""):find("^References: ")
end, "indexed references in the picker")
t.keys "C-g"
t.settle()
t.lua 'ned.opt.symbol.show = "buffer"'
t.keys "M-/"
local xref = wait_for(function()
  return t.buffer "references"
end, "the references")
t.ok(xref:find("void scale_items(int n) {", 1, true), "the definition: " .. xref)
t.ok(xref:find("5: scale_items(scale_total);", 1, true) or xref:find("scale_items(scale_total);", 1, true),
  "a use: " .. xref)
t.ok(xref:find("void scale_items(int n) {", 1, true) < xref:find("scale_items(scale_total);", 1, true),
  "definitions first: " .. xref)
t.ok(not xref:find("scale_total = 2", 1, true), "not a longer name: " .. xref)
