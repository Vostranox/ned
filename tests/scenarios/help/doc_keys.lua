-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Documentation and errors show the current binding or fall back to the command name.

local t = ned.test
t.area_keys()
t.file(t.lua "return ned.dirs.config" .. "/keys/alternate.lua", [[
return {
  areas = require "ned.keys.areas",
  maps = {
    global = { ["C-/"] = "prefix.universal" },
    picker = { ["C-f"] = "prompt.layout_toggle" },
  },
}
]])
t.scheme "alternate"
t.lua [[ ned.opt.prompt.layout = "inline" ]]

local function page()
  t.keys "<f1> x buffer.switch RET"
  return t.buffer "Help" or ""
end

local function mx_row(name)
  name = name or "buffer.switch"
  t.keys "M-x"
  t.type(name)
  t.settle()
  t.keys "C-f"
  t.settle()
  local rows = t.buffer "completions" or ""
  t.keys "C-g"
  t.settle()
  local at = rows:find(name, 1, true)
  return at and rows:match("[^\n]*", at) or rows
end

t.ok(page():find("Switch to a buffer; with C-/ also to recent files", 1, true), t.buffer "Help")
t.ok(mx_row():find("with C-/ also", 1, true), mx_row())

t.keys "<f1> x edit.newline_no_comment RET"
t.ok((t.buffer "Help" or ""):find("as `M-x edit.electric_newline` does", 1, true), t.buffer "Help")

t.lua [[
  ned.spawn(function()
    local _, e = pcall(ned.command.run, "pkg.update_apply")
    _G.doc_keys_error = type(e) == "table" and e.message or tostring(e)
  end)
]]
t.settle()
local message = t.lua [[ return _G.doc_keys_error ]]
t.ok(message and message:find("No package updates to apply", 1, true), message)
t.ok(not message:find("\\[", 1, true), message)

t.config [[
  ned.keys.set("global", "C-M-/", "prefix.universal")
  ned.keys.set("global", "C-/", "buffer.switch")
]]
t.ok(page():find("Switch to a buffer; with C-M-/ also to recent files", 1, true), t.buffer "Help")
t.ok(mx_row():find("with C-M-/ also", 1, true), mx_row())

t.config [[ ned.keys.set("global", "C-M-/", false) ]]
t.ok(page():find("with M-x prefix.universal also", 1, true), t.buffer "Help")
t.ok(mx_row():find("with M-x prefix.universal also", 1, true), mx_row())

-- Redefining a command can reuse its ID before the palette sees the removal.
for _, doc in ipairs { "Original documentation", "Updated documentation" } do
  t.lua(([[summary_cmd = ned.command.define("user.summary", { doc = %q, run = function() end })]]):format(doc))
  local row = mx_row("user.summary")
  t.ok(row:find(doc, 1, true), row)
  t.lua "summary_cmd:remove()"
end

t.lua [[ ned.option.set("keys.scheme", "area-keys") ]]
t.settle()
t.ok(page():find("with C-u also", 1, true), t.buffer "Help")
