-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The Lua sandbox rejects bytecode and limits blocking file reads to startup.

local t = ned.test
t.area_keys()
local notes = t.file("notes.txt", "first\nsecond\n")
local evil = t.file("modules/evil.lua", string.dump(function() return "ran from bytecode" end))
t.file("modules/plain.lua", "return 'loaded as text'")
local ok, err = t.config(([[
  local notes, modules = %q, %q
  during = {
    open = io.open("/nonexistent/ned-sandbox") == nil,
    write = tostring(select(2, pcall(io.open, "/nonexistent/ned-sandbox", "w"))),
    first = io.open(notes):read("l"),
  }
  kept = io.open(notes)
  lines = io.lines(notes)
  removed = {
    os.execute, os.exit, os.remove, os.rename, os.tmpname, os.setlocale, io.popen, io.read, io.write,
    io.tmpfile, io.stdin, io.stdout, io.stderr, dofile, loadfile, debug.sethook, debug.getlocal,
    package.loadlib, require("debug").sethook, require("debug").getupvalue, require("debug").getregistry,
  }
  kept_debug = type(debug.traceback) == "function" and type(debug.getinfo) == "function"
    and require("debug") == debug
  local chunk, why = load(string.dump(function() end))
  binary = chunk == nil and why
  text = load("return 1 + 1")()
  package.path = modules .. "/?.lua"
  plain = require("plain")
  local loaded, refused = pcall(require, "evil")
  bytecode = { loaded = loaded, refused = tostring(refused) }
]]):format(notes, (evil:gsub("/evil%.lua$", ""))))
t.ok(ok, err)
t.eq(t.lua "return during.open", true, "io.open reads while init.lua loads")
t.ok(t.lua("return during.write"):find("may only read", 1, true), "io.open refuses to write")
t.eq(t.lua "return during.first", "first", "a startup file reads a file")
t.eq(t.lua "return next(removed)", nil, "removed functions")
t.eq(t.lua "return kept_debug", true, "debug.traceback and debug.getinfo stay")
t.eq(type(t.lua "return binary"), "string", "binary chunks are refused")
t.eq(t.lua "return text", 2, "text chunks load")
t.eq(t.lua "return plain", "loaded as text", "require loads a module as text while init.lua loads")
t.eq(t.lua "return bytecode.loaded", false, "require refuses a module file holding bytecode")
local refused = t.lua "return bytecode.refused"
t.ok(refused:find("error loading module 'evil'", 1, true), refused)

local function after_startup(code, what)
  local message = t.lua(("return tostring(select(2, pcall(function() %s end)))"):format(code))
  t.ok(message:find("only while startup files load", 1, true), what .. ": " .. message)
end
after_startup("return io.open('/etc/hostname')", "io.open after startup")
after_startup("return kept:read('a')", "a kept handle's read after startup")
after_startup("return kept:seek('set')", "a kept handle's seek after startup")
after_startup("return kept:lines()", "a kept handle's lines after startup")
after_startup("return lines()", "a line iterator made during startup")
after_startup("return package.searchpath('plain', package.path)", "package.searchpath after startup")
t.ok(
  t.lua("return tostring(select(2, pcall(io.lines)))"):find("needs a file", 1, true),
  "io.lines without a file name"
)
t.ok(
  t.lua("return tostring(select(2, pcall(require, 'user.missing')))"):find("module not cached", 1, true),
  "require after startup"
)
