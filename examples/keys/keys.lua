-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

ned.opt.keys.scheme = "emacs"

-- Directory bindings take priority. `false` unbinds a key.
ned.keymap.set("global", "<f5>", "file.recent")
ned.keymap.set("dir", "<f5>", "buffer.revert")
ned.keymap.set("global", "C-z", false)

ned.keymap.set("global", "C-c f f", "project.find_file")
ned.keymap.set("global", "C-c f g", "grep.project")

-- A new group after the leader, here v. The key hints show its title.
ned.opt.keys.leader_alt = "M-m"
ned.keymap.define("my-compare", { doc = "Compare." })
ned.keymap.set("leader", "v", ned.keymap.ref("my-compare"))
ned.keymap.set("my-compare", "h", "compare.with_head")
ned.keymap.set("my-compare", "r", "compare.with_revision")

ned.keymap.set("global", "<f6>", function()
  ned.command.run "file.save"
  ned.command.run "compile.recompile"
end)
