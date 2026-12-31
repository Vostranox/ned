-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- For every kind of target, also in the places below.
ned.keymap.set_many("actions", {
  ["C-."] = ned.cmd.act.cycle,
  ["C-h"] = ned.cmd.act.help,
  ["E"]   = { cmd = ned.cmd.prompt.export, when = "prompt.picking" },
  ["i"]   = ned.cmd.act.insert,
  ["w"]   = ned.cmd.act.copy,
})

ned.keymap.set_many("actions:file", {
  ["!"]   = ned.cmd.act.shell_command,
  ["&"]   = ned.cmd.act.async_shell_command,
  ["="]   = ned.cmd.compare.files,
  ["I"]   = ned.cmd.act.insert_relative_path,
  ["RET"] = ned.cmd.file.find,
  ["T"]   = { cmd = ned.cmd.prompt.index_files, when = "prompt.picking_files" },
  ["W"]   = ned.cmd.act.copy_relative_path,
  ["X"]   = ned.cmd.act.extract,
  ["c"]   = ned.cmd.act.copy_file,
  ["d"]   = ned.cmd.act.delete_file,
  ["j"]   = ned.cmd.act.dir_jump,
  ["r"]   = ned.cmd.act.rename_file,
  ["x"]   = ned.cmd.act.open_externally,
})

-- A directory also has the keys of a file.
ned.keymap.set_many("actions:dir", {
  ["C f"] = ned.cmd.act.find_here,
  ["C r"] = ned.cmd.act.search_here,
})

ned.keymap.set_many("actions:buffer", {
  ["="]   = ned.cmd.compare.buffers,
  ["?"]   = ned.cmd.act.describe_buffer,
  ["RET"] = ned.cmd.act.jump,
  ["j"]   = ned.cmd.act.dir_jump,
  ["k"]   = ned.cmd.act.kill_buffer,
  ["r"]   = ned.cmd.act.rename_buffer,
  ["v"]   = ned.cmd.act.buffer_visibility,
  ["x"]   = ned.cmd.act.open_externally,
})

ned.keymap.set_many("actions:command", {
  ["b"] = ned.cmd.help.where_is,
  ["h"] = ned.cmd.help.describe_command,
  ["x"] = ned.cmd.act.run,
})

ned.keymap.set_many("actions:location", {
  ["RET"] = ned.cmd.act.jump,
})

ned.keymap.set_many("actions:url", {
  ["RET"] = ned.cmd.act.jump,
  ["x"]   = ned.cmd.act.open_externally,
})

ned.keymap.set_many("actions:symbol", {
  ["RET"] = ned.cmd.symbol.definition,
  ["a"]   = ned.cmd.symbol.search,
  ["h"]   = { cmd = ned.cmd.help.at_point, when = "help.local_help" },
  ["n"]   = ned.cmd.act.next_symbol,
  ["o"]   = ned.cmd.search.lines,
  ["p"]   = ned.cmd.act.previous_symbol,
  ["r"]   = ned.cmd.symbol.references,
})
