-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Rebinding quit commands cannot close a rebase todo list while Git waits for it.

local t = ned.test
t.scheme "ned-adv360"
local first = "pick 1234567 Update readme\n"
local second = "pick 2345678 Add helper\n"
t.open(t.file("git-rebase-todo", first .. second))
t.eq(t.lua [[ return ned.mode.current() ]], "git-rebase-plan")
t.eq(t.lua [[ return ned.keymap.lookup("SPC").prefix ]], true)
for key, command in pairs {
  ["SPC m h"] = "git.dispatch", e = "move.up",
  ["<backspace>"] = "edit.delete_backward_dwim", ["S-<backspace>"] = "edit.delete_backward_dwim",
  ["M-n"] = "compile.project", ["M-N"] = "compile.project", ["M-x"] = "command.execute",
  m = "git.rebase_edit_line", ["M-a"] = "git.rebase_move_down", ["M-e"] = "git.rebase_move_up",
  RET = "git.rebase_show_commit", DEL = "git.rebase_show_or_scroll_down",
} do
  t.eq(t.lua(("return ned.keymap.lookup(%q).cmd"):format(key)), command, key)
end
t.lua [[ local v = ned.view.current(); v:set_selections({ v.buffer:pos { line = 2, col = 0 } }) ]]
t.keys "C-x C-t"
t.expect_text("git-rebase-todo", second .. first)

t.lua [[
  ned.keymap.global("<f7>", "window.quit")
  ned.keymap.global("<f8>", "window.quit_and_kill")
]]
for _, key in ipairs { "q", "<f7>", "<f8>" } do
  t.eq(t.lua(("return ned.keymap.lookup(%q).undefined"):format(key)), true, key)
  t.keys(key)
  t.settle()
  t.eq(t.lua [[ return ned.buffer.current().name ]], "git-rebase-todo", key)
end
t.lua [[ ned.keymap.set("page", "q", "move.down") ]]
t.eq(t.lua [[ return ned.keymap.lookup("q").cmd ]], "move.down", "q can still run another command")
