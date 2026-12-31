-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

ned.keymap.set("global", "<f1>", ned.keymap.ref("help-prefix"))

ned.keymap.set_many("help-prefix", {
  ["<f1>"] = ned.cmd.help.search,
  ["C-h"]  = ned.cmd.help.search,
  ["?"]    = ned.cmd.help.help,
  ["."]    = ned.cmd.help.at_point,
  ["a"]    = { cmd = ned.cmd.help.search, args = { "commands" } },
  ["b"]    = ned.cmd.help.describe_bindings,
  ["c"]    = ned.cmd.help.describe_key_briefly,
  ["C"]    = ned.cmd.help.describe_encoding,
  ["C-a"]  = ned.cmd.help.about,
  ["C-c"]  = ned.cmd.help.license,
  ["C-w"]  = ned.cmd.help.license,
  ["e"]    = ned.cmd.messages.show,
  ["f"]    = ned.cmd.help.describe_function,
  ["i"]    = { cmd = ned.cmd.help.search, args = { "guides" } },
  ["k"]    = ned.cmd.help.describe_key,
  ["l"]    = ned.cmd.help.lossage,
  ["m"]    = ned.cmd.help.describe_mode,
  ["o"]    = ned.cmd.help.search,
  ["p"]    = ned.cmd.help.packages,
  ["P"]    = ned.cmd.help.describe_package,
  ["q"]    = ned.cmd.help.quit,
  ["s"]    = ned.cmd.help.describe_syntax,
  ["u"]    = { cmd = ned.cmd.help.search, args = { "options" } },
  ["v"]    = ned.cmd.help.describe_option,
  ["w"]    = ned.cmd.help.where_is,
  ["x"]    = ned.cmd.help.describe_command,
})
-- The title in the key hints.
ned.keymap.define("help-prefix", { doc = "help" })

ned.keymap.__help_history = {
  ["C-c C-b"] = ned.cmd.help.back,
  ["C-c C-f"] = ned.cmd.help.forward,
}
ned.keymap.set_many("help-page", ned.keymap.__help_history)

ned.keymap.set_many("help-page", {
  ["l"] = ned.cmd.help.back,
  ["r"] = ned.cmd.help.forward,
})

-- Leave M-n and M-p free because man -a opens as one page.
ned.keymap.set_many("manual-page", {
  ["."]   = ned.cmd.move.buffer_start,
  ["RET"] = ned.cmd.man.follow,
  ["g"]   = ned.cmd.man.goto_section,
  ["k"]   = ned.cmd.man.kill,
  ["m"]   = ned.cmd.man.open,
  ["n"]   = ned.cmd.man.next_section,
  ["p"]   = ned.cmd.man.previous_section,
  ["r"]   = ned.cmd.man.follow_reference,
  ["s"]   = ned.cmd.man.see_also,
  ["u"]   = ned.cmd.buffer.revert,
})

ned.keymap.set("message-log-override", "w", ned.cmd.messages.copy)
