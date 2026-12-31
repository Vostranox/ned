-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Switching or saving a key scheme applies it live and preserves each binding's source.

local t = ned.test
t.scheme "ned-adv360"

local function runs(keys)
  return t.lua(([[ local found = ned.keymap.lookup(%q)
                   return found.cmd or (found.prefix and "prefix") or "undefined" ]]):format(keys))
end

t.file("notes.txt", "notes\n")
t.open "notes.txt"
t.eq(t.lua [[ return ned.modal.current() ]], "normal", "ned-adv360 starts text in normal state")
t.lua [[ ned.option.set("keys.scheme", "emacs") ]]
t.settle()
t.eq(t.lua [[ return require("ned.layouts").active() ]], "emacs", "emacs is active")
t.eq(runs "SPC", "edit.self_insert", "emacs's SPC types")
t.eq(t.lua [[ return ned.modal.current() ]], "modeless", "and the buffer left normal state")
for key, command in pairs {
  ["C-."] = "act.at_point",
  ["C-<"] = "cursors.mark_previous",
  ["C-="] = "select.match_around",
  ["C->"] = "cursors.mark_next",
  ["C-S-c C-S-c"] = "cursors.line_starts",
  ["C-c C-<"] = "cursors.mark_all_dwim",
  ["C-x g"] = "git.status_dwim",
  ["C-x p g"] = "grep.project",
  ["C-x w ^ f"] = "window.pop_out",
  ["M-g I"] = "symbol.pick_project",
  ["M-g f"] = "lsp.diagnostics_pick",
  ["M-g g"] = "goto.line",
  ["M-g k"] = "mark.pick_global",
  ["M-g m"] = "mark.pick",
  ["M-g o"] = "outline.pick",
  ["M-o"] = "window.other",
  ["M-s c"] = "file.locate",
  ["M-s d"] = "file.find_here",
  ["M-s g"] = "grep.here",
  ["M-s l"] = "search.lines",
  ["M-s o"] = "search.lines",
  ["M-s r"] = "grep.project",
  ["M-!"] = "shell.async_here",
  ["C-x v v"] = "git.file_dispatch",
  ["M-m /"] = "grep.project",
  ["M-m SPC"] = "file.find_project",
  ["M-m a SPC"] = "agents.next_waiting",
  ["M-m b s"] = "buffer.scratch",
  ["M-m c p"] = "compile.project",
  ["M-m d j"] = "dir.jump_dwim",
  ["M-m e d"] = "edit.duplicate",
  ["M-m f ."] = "file.find_at_point",
  ["M-m g L"] = "git.log_line",
  ["M-m i s"] = "pin.set",
  ["M-m k r"] = "cursors.regexp_mark",
  ["M-m l o"] = "live.side_focus",
  ["M-m o"] = "settings.menu",
  ["M-m p p"] = "project.switch",
  ["M-m r x"] = "replace.query_regexp",
  ["M-m t I"] = "terminal.insert_history",
  ["M-m t r"] = "terminal.send_region",
  ["M-m w s"] = "window.swap",
} do
  t.eq(runs(key), command, key)
end
for _, key in ipairs {
  "C-c g", "C-c m", "C-x C-t", "M-m b b", "M-m f f", "M-m f s", "M-m h k", "M-m w v", "M-m w w",
  -- These actions need a directory listing, a Live entry, a terminal or a side panel.
  "M-m d f", "M-m l a", "M-m l k", "M-m l c", "M-m l x", "M-m l d", "M-m t c", "M-m t d", "M-m w o", "M-m w c",
} do
  t.eq(runs(key), "undefined", key)
end
t.lua [[ ned.option.set("keys.scheme", "ned-adv360") ]]
t.settle()
t.eq(t.lua [[ return ned.modal.current() ]], "normal", "the buffer is modal again")
t.eq(runs "M-o", "dir.zoxide", "the other scheme keeps its own override")

local config = t.lua "return ned.dirs.config"
t.open(t.file(config .. "/keys/mine.lua", ""))
t.lua [[
  local b = ned.view.current().buffer
  b:insert(0, 'return { inherits = "emacs", maps = { global = { ["C-c t"] = "undo.undo" } } }\n')
]]
t.lua [[ ned.spawn(function() ned.command.run("file.save") end) ]]
t.settle()
t.ok(t.lua [[ for _, n in ipairs(ned.keys.schemes()) do if n == "mine" then return true end end return false ]],
  "listed beside the shipped schemes")
t.lua [[ ned.option.set("keys.scheme", "mine") ]]
t.settle()
t.eq(t.lua [[ return require("ned.layouts").active() ]], "mine", "the user's scheme is active")
t.eq(runs "C-c t", "undo.undo", "its own key")
t.ok(t.lua [[ return #ned.keymap.where_is("file.find") > 0 ]], "a parent binding")
local where = t.lua [[ local d = ned.keys.describe("global", "C-c t") return d.file .. ":" .. tostring(d.line) ]]
t.ok(where:find("/keys/mine%.lua:1$") and not where:find("^keys/"), where)

t.lua [[
  local b = ned.view.current().buffer
  local text = b:text(0, b:len()):gsub("undo%.undo", "undo.redo")
  b:replace(0, b:len(), text)
]]
t.lua [[ ned.spawn(function() ned.command.run("file.save") end) ]]
t.settle()
t.eq(runs "C-c t", "undo.redo", "the saved file applies again")
t.expect_echo_match "keys%.scheme: mine applied again"

t.keys "M-x"
t.type "settings.menu"
t.keys "RET C-s keymap ESC"
t.eq(runs "RET", "menu.push_item", "Escape kept the matching menu item")
t.keys "RET"
t.ok(t.screen():find("m  scheme [mine]", 1, true), t.screen())
t.keys "C-g C-g"

local function write(name, text)
  local f = assert(io.open(config .. "/keys/" .. name, "wb"))
  f:write(text)
  f:close()
end
write("ext.lua", 'return { inherits = "emacs", maps = { global = { ["C-c e"] = "undo.undo" } } }\n')
t.lua [[ ned.option.set("keys.scheme", "ext") ]]
t.settle()
t.eq(t.lua [[ return require("ned.layouts").active() ]], "ext", "found once asked for")
t.eq(runs "C-c e", "undo.undo", "its key")
write("ext.lua", 'return { inherits = "emacs", maps = { global = { ["C-c e"] = "undo.redo" } } }\n')
t.keys "M-x"
t.type "settings.reload"
t.keys "RET"
t.settle()
t.eq(runs "C-c e", "undo.redo", "settings.reload applies the edited file")

t.lua [[ ned.option.set("keys.scheme", "mine") ]]
t.settle()
t.open(config .. "/keys/fold/init.lua")
t.lua [[ ned.view.current().buffer:insert(0, 'return { inherits = "emacs" }\n') ]]
t.lua [[ ned.spawn(function() ned.command.run("file.save") end) ]]
t.settle()
t.keys "M-x"
t.type "keys.export"
t.keys "RET"
t.type "fold"
t.keys "RET"
t.settle()
t.expect_echo_match "^Your key scheme fold is the folder .*/keys/fold/: export under another name$"
t.ok(not io.open(config .. "/keys/fold.lua", "rb"), "no fold.lua beside the folder")
t.lua [[ ned.option.set("keys.scheme", "fold") ]]
t.settle()
t.eq(t.lua [[ return require("ned.layouts").active() ]], "fold", "the folder scheme still loads")
