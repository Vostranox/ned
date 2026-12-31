-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

ned.keymap.set_many("global", {
  ["C-g"]         = ned.cmd.keyboard.quit_dwim,
  ["C-x C-c"]     = ned.cmd.editor.exit,
  ["M-x"]         = ned.cmd.command.execute,
  ["[printable]"] = ned.cmd.edit.self_insert,
})

ned.keymap.set_many("prompt", {
  ["C-g"] = ned.cmd.prompt.abort,
  ["RET"] = ned.cmd.prompt.submit,
})

ned.keymap.set_many("question", { ["C-g"] = ned.cmd.prompt.abort })

ned.keymap.set_many("yes-or-no", { ["C-g"] = ned.cmd.prompt.abort })

-- [t] stops letters before the buffer's bindings. [printable] also keeps
-- the menu open, since transient maps ignore defaults when deciding to stay.
local unused_letter = { cmd = "undefined", when = "menu.letter" }
ned.keymap.set_many("menu", { ["[t]"] = unused_letter, ["[printable]"] = unused_letter })

-- Clear the selected name even if the scheme normally deletes one character.
ned.keymap.set_many("prompt:rename", {
  ["<backspace>"]  = ned.cmd.edit.delete_backward_dwim,
  ["<deletechar>"] = ned.cmd.edit.delete_forward_dwim,
  ["DEL"]          = ned.cmd.edit.delete_backward_dwim,
})
