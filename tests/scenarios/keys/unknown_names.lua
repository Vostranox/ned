-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- A mode or place that nothing defines is reported with its file and line wherever a script or a
-- setting can write one. Taken names are refused.

local t = ned.test

local modes = {
  "special", "fundamental", "prog", "help", "man", "messages", "term", "compile", "live", "agents", "git",
  "git-process", "git-commit", "git-gutter", "git-blob", "dir-side", "edit-session", "file-conflict", "lsp-servers",
  "lsp-diagnostics", "pkg-update", "mode:dir",
}
local places = {
  "mode:dir", "minor:dir-side", "state:normal", "state:terminal", "section:git-hunk", "act:file", "prefix:terminal",
  "prompt:candidates", "prompt:live", "isearch", "isearch:list", "override", "cursors", "snippet:fields", "list:edit",
  "diff:edit", "completion:list", "menu:navigation", "prompt:mx", "git-gutter", "match", "leader.find",
}
local function lua_list(names) return '{ "' .. table.concat(names, '", "') .. '" }' end

local ok, err = t.config(([[
for _, mode in ipairs(%s) do
  ned.on("mode.enabled:" .. mode, print)
  ned.on("buffer.saved", print, { mode = mode })
  ned.modal.initial_state { [mode] = "normal" }
  ned.snippet.define { key = "x", body = "y", mode = mode }
  ned.session.recipe(mode, { save = print, restore = print })
  ned.filetype.add { ext = "x", mode = mode }
  ned.popup.match { mode = mode }
  ned.mode.remap("text", mode)
  ned.opt.mode.files = { ["*.x"] = mode }
  ned.lsp.register { name = "x", modes = { mode }, cmd = { "x" } }
end
]]):format(lua_list(modes):gsub("%%", "%%%%")))
t.ok(ok, err)
t.settle()
local log = t.buffer "Messages" or ""
for _, mode in ipairs(modes) do
  for line = 2, 11 do
    local wanted = ("[ned][warning] init.lua:%d: unknown mode %s\n"):format(line, mode)
    -- An initial state knows its table, not the key a loop computes.
    if line ~= 4 then t.ok(log:find(wanted, 1, true), wanted) end
  end
  t.ok(log:find("unknown mode " .. mode .. "\n", 1, true), mode)
end

ok, err = t.config(([[
for i, place in ipairs(%s) do
  ned.command.define("names.during_" .. i, { doc = "Test.", states = { place }, run = print })
  ned.command.define("names.doc_" .. i, { doc = "See `\\<" .. place .. ">\\[file.save]`.", run = print })
  ned.keymap.define("names-" .. i, { parents = { place } })
  ned.keymap.set("global", "C-c " .. string.char(96 + i), ned.keymap.ref(place))
end
]]):format(lua_list(places)), "local.lua")
t.ok(ok, err)
t.settle()
log = t.buffer "Messages" or ""
for _, place in ipairs(places) do
  for line = 2, 4 do
    local wanted = ("[ned][warning] local.lua:%d: unknown place %s\n"):format(line, place)
    t.ok(log:find(wanted, 1, true), wanted)
  end
  local wanted = ("[ned][warning] local.lua:5: unknown keymap %s\n"):format(place)
  t.ok(log:find(wanted, 1, true), wanted)
end

-- A package that waits for a mode, by its manifest and by the line that adds it.
local late = t.file("late/ned-plugin.toml", 'name = "late"\n\n[lazy]\nmodes = [\n  "text",\n  "prog",\n]\n')
t.file("late/lua/late/init.lua", "return {}\n")
t.file("later/lua/later/init.lua", "return {}\n")
local dir = late:match "^(.*)/late/ned%-plugin%.toml$"
ok, err = t.config(([[
ned.pkg.add { "late", dir = "%s/late" }
ned.pkg.add { "file:%s/later", lazy = { modes = { "special" } } }
]]):format(dir, dir), "packages.lua")
t.ok(ok, err)
t.settle()
log = t.buffer "Messages" or ""
t.ok(log:find("[ned][warning] late/ned-plugin.toml:6: unknown mode prog\n", 1, true), log)
t.ok(log:find("[ned][warning] packages.lua:2: unknown mode special\n", 1, true), log)

-- A scheme's names are found in the scheme's file.
t.file(t.lua "return ned.dirs.config" .. "/keys/names.lua", [[
return {
  areas = require "ned.keys.areas",
  replace = { "global", "special", "override" },
  initial_states = {
    text = "normal", messages = "normal", ["help-page"] = "special",
  },
  maps = { ["mode:hex"] = { x = "file.save" }, global = { ["C-c x"] = { keymap = "help" } } },
}
]])
t.scheme "names"
log = t.buffer "Messages" or ""
for line, message in pairs {
  [3] = "unknown place override", [5] = "unknown mode messages", [7] = "unknown keymap mode:hex",
} do
  t.ok(log:find(("names.lua:%d: %s\n"):format(line, message), 1, true), message .. "\n" .. log)
end
t.ok(log:find("names.lua:7: unknown keymap help\n", 1, true), log)
t.ok(not log:find("unknown place special\n", 1, true), log)
t.ok(not log:find("unknown state special\n", 1, true), log)

-- Keys of a state that sends every key to a terminal's program never run.
t.config([[ ned.modal.keys("char", { x = "file.save" }) ]], "local.lua")
t.settle()
t.ok((t.buffer "Messages"):find("local.lua:1: keys in terminal-input-unused never run; use terminal-input\n", 1, true))

local function refused(code, message)
  local done, why = t.config(code, "local.lua")
  t.eq(done, false, code)
  t.ok(tostring(why):find(message, 1, true), tostring(why))
end
refused([[ ned.mode.define_minor("search", {}) ]], "mode `search`: the name is taken by a place of ned")
refused([[ ned.mode.define_major("special", {}) ]], "mode `special`: the name is taken by a modal state of ned")
refused([[ ned.modal.state { name = "git-status" } ]], "modal state `git-status`: the name is taken by a mode of ned")
refused([[ ned.mode.define_major("notes", {}); ned.modal.state { name = "notes" } ]],
  "modal state `notes`: the name is taken by a mode of local.lua")
t.ok(t.config([[ ned.modal.state { name = "notes" } ]], "local.lua"), "free again after the failed file")
