-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- ext: proc

-- Exported keys load as a scheme. Re-exporting preserves edits in numbered backups.

local t = ned.test
t.file(t.lua "return ned.dirs.config" .. "/keys/before.lua", [[
return {
  areas = require "ned.keys.areas",
  options = { ["keys.leader_alt"] = "M-m" },
  initial_states = { text = "normal", plain = "normal", ["help-page"] = "special" },
  keymaps = { leader = { doc = "Test commands." } },
  maps = { leader = { g = "git.status_pick" }, global = { ["C-a"] = "move.down", ["C-x C-f"] = "file.find" } },
}
]])
t.scheme "before"

t.lua [[ ned.keymap.set("global", "C-c x", "buffer.switch") ]]
t.lua [[ special_key = ned.keymap.set("special", "<f17>", "move.down") ]]
t.lua [[ ned.keymap.set("global", "C-c Q a b c d e f g h", "buffer.list") ]]
t.lua [[ ned.keys.set("global", "<f19>", function() end) ]]
t.keys "M-x"
t.type "keys.export"
t.keys "RET"
t.type "exported"
t.keys "RET"
t.settle()
t.expect_echo_match 'keys%.scheme = "exported" chooses it'

local config = t.lua "return ned.dirs.config"
local f = assert(io.open(config .. "/keys/exported.lua", "rb"))
local text = f:read("a")
t.ok(text:find("C-c Q a b c d e f g h",1,true), "long implicit prefixes survive export")
f:close()
t.ok(text:find('"terminal"', 1, true), "keep the terminal's alternate leader in sync")
t.ok(text:find('-- Omitted ["<f19>"]', 1, true) and not text:find("lambda@", 1, true), "name the omitted key")
t.expect_messages "Omitted global <f19>"
t.ok(not text:find("inherits =", 1, true), "and no parent")
t.ok(text:find('["C-c x"] = ned.cmd.buffer.switch', 1, true), "the user's binding, as its handle")
t.ok(text:find('["<next>"] = ned.cmd.view.page_down', 1, true), "a key file's")
t.ok(text:find('["keys.leader"] = "SPC"', 1, true), "the leader option")
t.ok(text:find('["keys.leader_states"] = { "normal", "special" }', 1, true), "the default leader states")
t.ok(not text:find('["SPC"] = { keymap = "leader" }', 1, true), "no fixed opener")
local repeats = text:match("\n  repeats = {\n(.-)\n  },\n") or ""
t.ok(repeats:find('["="] = ned.cmd.image.zoom_adjust', 1, true),
  "a key file's repeat group, which `areas = {}` would hide:\n" .. repeats)

local function runs(keys)
  return t.lua(([[ local found = ned.keymap.lookup(%q)
                   return found.cmd or (found.prefix and "prefix") or "undefined" ]]):format(keys))
end
t.ok(text:find('["help-page"] = "special"', 1, true), "the scheme's initial state for help")
t.ok(text:find('["leader"] = { doc = ', 1, true), "the maps' docs")
t.file("notes.txt", "notes\n")
t.open "notes.txt"
local before = { runs "SPC g", runs "C-x C-f", runs "C-c x", runs "C-a", runs "M-m g" }
t.lua [[ special_key:remove() ]]
t.lua [[ ned.option.set("keys.scheme", "exported") ]]
t.settle()
t.eq(t.lua [[ return require("ned.layouts").active() ]], "exported", "the export loads at once")
t.ok(not t.buffer("Messages"):find("cannot load", 1, true), "without a word of failure")
local after = { runs "SPC g", runs "C-x C-f", runs "C-c x", runs "C-a", runs "M-m g" }
t.eq(table.concat(after, " "), table.concat(before, " "), "the export resolves the same keys")
t.lua [[ ned.mode.set("help-page") ]]
t.eq(t.lua [[ return ned.modal.current() ]], "special")
t.eq(runs "<f17>", "move.down", "the exported special binding works without the user's binding")
t.eq(runs "SPC g", before[1], "the same leader works in special state")
t.file("more.txt", "more\n")
t.open "more.txt"
t.eq(t.lua [[ return ned.modal.current() ]], "normal", "a text buffer starts in normal state")

local path = config .. "/keys/exported.lua"
local edit = assert(io.open(path, "ab"))
edit:write("-- my edit\n")
edit:close()
t.keys "M-x"
t.type "keys.export"
t.keys "RET"
t.type "exported"
t.keys "RET"
t.settle()
local log = t.buffer "Messages"
t.ok(log:find("the earlier file is .*exported%.lua~"), log)
t.ok(log:find("keys.scheme: exported applied again", 1, true), "the active scheme follows its file")
local backup = assert(io.open(path .. "~", "rb"))
t.ok(backup:read("a"):find("-- my edit\n", 1, true), "the backup holds the edit")
backup:close()

local function contents(p)
  local file = assert(io.open(p, "rb"))
  local data = file:read("a")
  file:close()
  return data
end
local function export_edit(data)
  local file = assert(io.open(path, "wb"))
  file:write(data)
  file:close()
  t.keys "M-x keys.export RET exported RET"
  t.settle()
end
local original = contents(path .. "~")
-- A failed directory sync can leave the backup in place.
if not t.windows and not t.proc.run("id", "-u").stdout:match("^0") then
  local dir = config .. "/keys"
  local mode = t.stat(dir).mode
  t.eq(t.proc.run("chmod", "300", dir).code, 0)
  export_edit(original)
  t.eq(t.proc.run("chmod", mode, dir).code, 0)
  t.eq(contents(path), original, "keep the edit until the backup name is on disk")
  t.expect_messages "Kept the source"
end
export_edit(original)
t.ok(contents(path) ~= original, "the export succeeds once the backup can be synced")
t.ok(not io.open(path .. ".~1~", "rb"), "identical backup reused")
local occupied = assert(io.open(path .. ".~1~", "wb"))
occupied:write("-- reserved\n")
occupied:close()
export_edit(original .. "-- another edit\n")
t.eq(contents(path .. "~"), original)
t.eq(contents(path .. ".~1~"), "-- reserved\n")
t.eq(contents(path .. ".~2~"), original .. "-- another edit\n")
