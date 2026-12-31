-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Inherited key schemes preserve binding locations and export as standalone layouts.

local t = ned.test
t.file(t.lua "return ned.dirs.config" .. "/keys/base.lua", [[
return {
  areas = require "ned.keys.areas",
  maps = { global = { ["C-x C-f"] = "file.find", ["C-x u"] = "undo.undo" } },
}
]])
t.scheme "base"
local keys = t.lua "return ned.dirs.config" .. "/keys/"

local function write(name, text)
  t.lua(([[ ned.spawn(function() ned.fs.write(%q, %q, { create_parents = true }) end) ]]):format(keys .. name, text))
  t.settle()
end

local function runs(k)
  return t.lua(([[ local found = ned.keymap.lookup(%q)
                   return found.cmd or (found.prefix and "prefix") or "undefined" ]]):format(k))
end

local function use(name)
  t.lua(([[ ned.option.set("keys.scheme", %q) ]]):format(name))
  t.settle()
  t.eq(t.lua [[ return require("ned.layouts").active() ]], name, name .. " is in force")
end

local function where(map, k)
  return t.lua(([[ local d = ned.keys.describe(%q, %q)
                   return d and (tostring(d.file) .. ":" .. tostring(d.line) .. " " .. d.class) ]]):format(map, k))
end

t.file("notes.txt", "notes\n")
t.open "notes.txt"

write("middle.lua", 'return { inherits = "base", maps = { global = {\n'
  .. '  ["C-c m"] = "undo.undo",\n  ["C-c o"] = "undo.undo",\n} } }\n')
write("top.lua", 'return { inherits = "middle", maps = { global = {\n'
  .. '  ["C-c t"] = "undo.redo",\n  ["C-c o"] = "undo.redo",\n  ["C-x u"] = false,\n} } }\n')
use "top"
t.ok(t.lua [[ for _, n in ipairs(ned.keys.schemes()) do if n == "middle" then return true end end return false ]],
  "the user's schemes are listed by name")
t.eq(runs "C-c t", "undo.redo", "top's own key")
t.eq(runs "C-c m", "undo.undo", "middle's key, inherited")
t.eq(runs "C-c o", "undo.redo", "the nearer scheme wins a key both bind")
t.eq(runs "<next>", "view.page_down", "an area key, at the chain's end")
t.eq(runs "SPC", "edit.self_insert", "SPC types")
t.ok(runs "C-x u" ~= "undo.undo", "false unsets the key base binds")

t.ok(where("global", "C-c t"):find("/keys/top%.lua:2 scheme$"), where("global", "C-c t"))
t.ok(where("global", "C-c m"):find("/keys/middle%.lua:2 scheme$"), where("global", "C-c m"))
t.ok(where("global", "C-c o"):find("/keys/top%.lua:3 scheme$"), where("global", "C-c o"))

t.keys "<f1> k C-c m"
local page = t.buffer "Help" or ""
t.ok(page:find("C-c m runs the command undo.undo (found in global, scheme class). It is set in ", 1, true), page)
t.ok(page:find("/keys/middle%.lua:2%.\n"), page)
local line = page:match "\n  (ned%.keys%.set%b())\n"
t.eq(line, 'ned.keys.set("global", "C-c m", "undo.undo")', "the line to copy")
t.lua((line:gsub('"undo%.undo"', '"undo.redo"')))
t.eq(runs "C-c m", "undo.redo", "the copied line rebinds the key")
t.lua [[ ned.keys.unset("global", "C-c m") ]]

local probes = { "C-c t", "C-c o", "C-x C-f", "<next>", "C-x u", "SPC", "M-x" }
local function resolved()
  local out = {}
  for _, k in ipairs(probes) do
    out[#out + 1] = k .. "=" .. runs(k)
  end
  return table.concat(out, " ")
end
t.lua [[ ned.keys.set("global", "C-c m", "undo.undo") ]]
local before = resolved()
t.keys "M-x"
t.type "keys.export"
t.keys "RET"
t.type "flat"
t.keys "RET"
t.settle()
t.expect_echo_match 'keys%.scheme = "flat" chooses it'
local f = assert(io.open(keys .. "flat.lua", "rb"))
local exported = f:read "a"
f:close()
t.ok(not exported:find("inherits =", 1, true), "the export inherits nothing")
use "flat"
t.eq(resolved(), before, "the export resolves as the chain")

write("bare.lua", "return {}\n")
use "bare"
t.eq(runs "M-x", "command.execute", "M-x stays")
t.eq(runs "C-g", "keyboard.quit_dwim", "C-g stays")
t.eq(runs "C-x C-c", "editor.exit", "C-x C-c stays")
t.eq(runs "a", "edit.self_insert", "typing stays")
t.eq(runs "<next>", "undefined", "no area's key")

write("folded/init.lua", 'return { inherits = "base", maps = { global = { ["C-c f"] = "undo.undo" } } }\n')
write("folded/global.lua", 'return {\n  global = { ["C-c F"] = "undo.redo" },\n}\n')
use "folded"
t.eq(runs "C-c f", "undo.undo", "init.lua's key")
t.eq(runs "C-c F", "undo.redo", "the area file's key")
t.eq(runs "<next>", "view.page_down", "and the area key")
t.ok(where("global", "C-c F"):find("/keys/folded/global%.lua:2 scheme$"), where("global", "C-c F"))
