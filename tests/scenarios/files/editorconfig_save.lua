-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- EditorConfig overrides save defaults for trailing whitespace and final newlines.

local t = ned.test
t.area_keys()
local keep_config = t.file("keep/.editorconfig", "root = true\n[*]\ntrim_trailing_whitespace = false\ninsert_final_newline = false\n")
local clean_config = t.file("clean/.editorconfig", "root = true\n[*]\ntrim_trailing_whitespace = true\ninsert_final_newline = true\n")

local function read(path)
  local f = assert(io.open(path, "rb"))
  local disk = f:read("a")
  f:close()
  return disk
end

local function save_as(path)
  t.lua(([[ned.spawn(function() ned.command.run("file.write", { %q }) end)]]):format(path))
  t.settle()
  t.eq(t.lua("return ned.buffer.current().path"), path)
  return read(path)
end

local scratch = clean_config:gsub("%.editorconfig$", "scratch.txt")
t.lua [[
  ned.opt.whitespace.trim_on_save = false
  ned.buffer.current():insert(0, "first  \n")
]]
t.eq(save_as(scratch), "first\n", "writing scratch applies the destination rules")
t.lua [[
  ned.opt.files.editorconfig = false
  ned.buffer.current():insert(0, "next  \n")
]]
t.keys "C-x C-s"
t.settle()
t.eq(read(scratch), "next  \nfirst\n", "disabling also clears a file written from scratch")
t.lua [[
  ned.opt.whitespace.trim_on_save = true
  ned.opt.files.editorconfig = true
]]

local function saved(name)
  local path = t.file(name, "int a;  \nint b;\t\nend")
  t.open(path)
  t.settle()
  t.lua [[ ned.buffer.current():insert(0, "x") ]]
  t.keys "C-x C-s"
  t.settle()
  return read(path)
end

for _, name in ipairs { "keep/a.txt", "keep/a.c" } do
  t.eq(saved(name), "xint a;  \nint b;\t\nend", name .. " keeps its blanks and its end")
end
t.lua [[
  ned.opt.whitespace.trim_on_save = false
  ned.opt.whitespace.final_newline = false
]]
for _, name in ipairs { "clean/a.txt", "clean/a.c" } do
  t.eq(saved(name), "xint a;\nint b;\nend\n", name .. " is cleaned")
end

t.lua [[ ned.opt.files.editorconfig = false ]]
t.eq(t.lua "return ned.opt.whitespace.trim_on_save", false, "the open file loses its override")
t.eq(saved("clean/disabled.txt"), "xint a;  \nint b;\t\nend", "a visit while disabled")
t.lua [[ ned.opt.files.editorconfig = true ]]
t.settle()
t.eq(t.lua "return ned.opt.whitespace.trim_on_save", true, "enabling reads the open file's settings")

local source = t.file("clean/source.txt", "one  \ntwo")
local keep = keep_config:gsub("%.editorconfig$", "copy.txt")
local clean = source:gsub("source%.txt$", "copy.txt")
local plain = t.file("plain/.editorconfig", "root = true\n"):gsub("%.editorconfig$", "copy.txt")

t.lua [[
  ned.opt.whitespace.trim_on_save = true
  ned.opt.whitespace.final_newline = true
]]
t.open(source)
t.settle()
t.eq(save_as(keep), "one  \ntwo", "the source's trim setting does not run")
t.lua [[ ned.buffer.current():insert(0, "x") ]]
t.keys "C-x C-s"
t.settle()
t.eq(read(keep), "xone  \ntwo", "the new scope stays")
t.lua [[
  ned.opt.whitespace.trim_on_save = false
  ned.opt.whitespace.final_newline = false
]]
t.eq(save_as(clean), "xone\ntwo\n", "both options apply on the first write")
t.lua [[ ned.buffer.current():insert(0, "again  \n") ]]
t.eq(save_as(plain), "again  \nxone\ntwo\n", "a missing property falls back to the global value")
t.eq(read(source), "one  \ntwo", "the original file stays untouched")

local function project(name, enabled, trim)
  local root = t.file(name .. "/.project", ""):match("^(.*)/%.project$")
  t.file(name .. "/.editorconfig", "root = true\n[*]\ntrim_trailing_whitespace = " .. tostring(trim) .. "\n")
  t.lua(([[ ned.option.set("files.editorconfig", %s, { project = %q }) ]]):format(tostring(enabled), root))
  t.open(t.file(name .. "/start.txt", "keep  \n"))
  t.settle()
  t.eq(t.lua "return ned.opt.files.editorconfig", enabled)
  return root .. "/copy.txt"
end

local disabled = project("ignore", false, true)
local enabled = project("protect", true, false)
t.eq(save_as(disabled), "keep  \n", "the destination ignores its trim rule")
t.eq(t.lua "return ned.opt.files.editorconfig", false)
t.lua [[ ned.opt.whitespace.trim_on_save = true ]]
t.eq(save_as(enabled), "keep  \n", "the destination protects spaces on the first write")
t.eq(t.lua "return ned.opt.files.editorconfig", true)

-- A global toggle must not reread a project that kept EditorConfig enabled.
t.file("protect/.editorconfig", "root = true\n")
t.lua [[
  ned.opt.files.editorconfig = false
  ned.opt.files.editorconfig = true
]]
t.settle()
t.eq(t.lua "return ned.opt.whitespace.trim_on_save", false)
t.keys "M-x editorconfig.apply RET"
t.settle()
t.eq(t.lua "return ned.opt.whitespace.trim_on_save", true, "a successful empty lookup clears the rule")

local notes = t.file("notes/.editorconfig", "root = true\n[*.md]\ncharset = utf-8-bom\nend_of_line = crlf\n")
  :gsub("%.editorconfig$", "notes.md")
t.lua [[
  ned.opt.whitespace.trim_on_save = true
  ned.opt.whitespace.final_newline = true
  ned.spawn(function() ned.command.run("file.new") end)
]]
t.settle()
t.lua [[ ned.buffer.current():insert(0, "one  \ntwo\n") ]]
t.eq(save_as(notes), "\239\187\191one  \r\ntwo\r\n", "the first write keeps hard breaks and uses the file format")
t.eq(t.lua("return ned.buffer.current().mode"), "markdown")
t.expect_text("notes.md", "one  \ntwo\n")
save_as(notes:gsub("notes%.md$", "renamed.txt"))
t.eq(t.lua("return ned.buffer.current().mode"), "text", "Save As redetects an automatic mode")
t.lua [[ ned.mode.set("text") ]]
save_as(notes:gsub("notes%.md$", "explicit.md"))
t.eq(t.lua("return ned.buffer.current().mode"), "text", "a manual choice survives Save As")

local root = t.file("trusted/.project", ""):gsub("/%.project$", "")
t.file("trusted/.ned/project.toml", [[
format = 1
[options]
"mode.files" = { "*.story" = "markdown" }
"files.eol" = "CRLF"
"files.encoding" = "UTF-8 with BOM"
]])
t.lua(("ned.opt.project.trusted_dirs = { %q }"):format(root))
t.lua [[ ned.spawn(function() ned.command.run("file.new") end) ]]
t.settle()
t.lua [[ ned.buffer.current():insert(0, "one  \ntwo\n") ]]
t.eq(save_as(root .. "/first.story"), "\239\187\191one  \r\ntwo\r\n", "first write into a trusted project")
t.eq(t.lua("return ned.buffer.current().mode"), "markdown")
t.expect_text("first.story", "one  \ntwo\n")

local draft = t.file("draft/.editorconfig", "root = true\n"):gsub("%.editorconfig$", "draft.txt")
t.open(draft)
t.settle()
t.file("draft/.editorconfig", "root = true\n[*]\ncharset = utf-8-bom\nend_of_line = crlf\n")
t.keys "M-x editorconfig.apply RET"
t.settle()
t.keys "a RET b C-x C-s"
t.settle()
t.eq(read(draft), "\239\187\191a\r\nb\r\n", "reapplying changes the format of an open new file")

local lf = t.file("line-breaks/.editorconfig", "root = true\n"):gsub("%.editorconfig$", "lf.txt")
t.open(lf)
t.settle()
t.lua [[ ned.option.set("files.eol", "CRLF", { buffer = ned.buffer.current() }) ]]
t.keys "a RET"
t.eq(t.buffer("lf.txt"), "a\r\n")
t.lua [[ ned.option.set("files.eol", "LF", { buffer = ned.buffer.current() }) ]]
t.keys "b RET C-x C-s"
t.settle()
t.eq(read(lf), "a\nb\n", "LF applies to both the old and the new break")
t.keys "c C-x C-s"
t.settle()
t.eq(read(lf), "a\nb\nc\n", "the second save keeps the earlier lines in LF")

local config = t.file("named/.editorconfig", [[
root = true
[*.txt]
charset = utf-8
end_of_line = lf
[*.bat]
charset = utf-8-bom
end_of_line = crlf
]])
local named = config:gsub("%.editorconfig$", "draft.txt")
t.open(named)
t.settle()
t.keys "a RET b RET"
local copy = config:gsub("%.editorconfig$", "copy.bat")
t.eq(save_as(copy), "a\nb\n", "a named draft already has a format")
t.eq(t.lua "return ned.buffer.current().modified", false, "the disk and buffer formats agree")
t.keys "C-x C-s"
t.settle()
t.eq(read(copy), "a\nb\n", "Save As leaves no pending change of format")
