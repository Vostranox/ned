-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Switching shipped key schemes keeps user bindings and explicit cursor settings.

local t = ned.test
t.scheme "ned-adv360"
t.file("notes.txt", "notes\n")
t.open "notes.txt"
local ok, err = t.config [[
copy_prefix = ned.keys.set("global", "C-c z", "undo.redo")
cut_prefix = ned.keys.set("global", "C-x C-f", "buffer.switch")
]]
t.ok(ok, err)

local function runs(k)
  return t.lua(([[ local found = ned.keymap.lookup(%q)
                   return found.cmd or (found.prefix and "prefix") or "undefined" ]]):format(k))
end

local first = t.lua [[ return require("ned.layouts").active() ]]
local sheet = t.lua [[ return ned.keys.reference() ]]
local schemes = t.lua [[ return ned.keys.schemes() ]]
t.eq(table.concat(schemes, " "), "emacs ned-adv360")
local seen = {}
for _, name in ipairs(schemes) do
  t.lua(([[ ned.option.set("keys.scheme", %q) ]]):format(name))
  t.settle()
  t.eq(t.lua [[ return require("ned.layouts").active() ]], name, name .. " is in force")
  t.eq(t.lua [[ return ned.option.get("keys.scheme") ]], name, name .. " is the option's value")
  t.eq(t.lua [[ return ned.option.get("cursor.shape", "global") ]], name == "emacs" and "bar" or "box", name)
  t.eq(runs "C-c z", "undo.redo", name .. " keeps the user's own key")
  t.eq(runs "C-x C-f", "buffer.switch", name .. " keeps the user's rebinding")
  t.ok(t.lua [[ return #ned.keymap.where_is("keyboard.quit_dwim") > 0 ]], name .. " can cancel")
  t.ok(not t.buffer("Messages"):find("cannot load", 1, true), name .. " loads without a word of failure")
  seen[#seen + 1] = name
end
t.ok(#seen == #schemes and seen[1] ~= nil, "every scheme was in force once")
t.lua(([[ ned.option.set("keys.scheme", %q) ]]):format(first))
t.settle()
t.eq(t.lua [[ return require("ned.layouts").active() ]], first, "back on the first scheme")
t.eq(t.lua [[ return ned.keys.reference() ]], sheet, "its key sheet as before the round")

t.file(t.lua "return ned.dirs.config" .. "/keys/clip.lua", [[
return { maps = { global = { ["C-c"] = "edit.copy_region", ["C-x"] = "edit.kill_region" } } }
]])
t.scheme "clip"
local added, why = t.config([[ second = ned.keys.set("global", "C-c y", "undo.undo") ]], "local.lua")
t.ok(added, why)
t.lua [[ copy_prefix:remove() ]]
t.eq(runs "C-c y", "undo.undo")
t.lua [[ second:remove(); cut_prefix:remove() ]]
t.eq(runs "C-c", "edit.copy_region")
t.eq(runs "C-x", "edit.kill_region")

local configured, reason = t.config([[ ned.opt.cursor.shape = "underline" ]], "cursor.lua")
t.ok(configured, reason)
for _, name in ipairs { first, "emacs" } do
  t.lua(([[ ned.opt.keys.scheme = %q ]]):format(name))
  t.settle()
  t.eq(t.lua [[ return ned.option.get("cursor.shape", "global") ]], "underline", name)
end
