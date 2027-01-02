-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

ned.opt.keys.scheme = "emacs"

-- F5 refreshes a directory listing and opens recent files elsewhere.
ned.keymap.set("global", "<f5>", "file.recent")
ned.keymap.set("dir", "<f5>", "buffer.revert")
ned.keymap.set("global", "C-z", false)  -- Remove the global binding.

-- Press Ctrl+C, then f, then f or g.
ned.keymap.set("global", "C-c f f", "project.find_file")
ned.keymap.set("global", "C-c f g", "grep.project")

-- Only offer uppercase when there's a selection.
ned.keymap.set("global", "C-c U", {
  cmd = "case.upcase_region",
  when = function(ctx) return ctx.region_active end,
})

-- Press M-m, then v to see the Compare group.
ned.opt.keys.leader_alt = "M-m"
ned.keymap.define("my-compare", { doc = "Compare." })
ned.keymap.set("leader", "v", ned.keymap.ref("my-compare"))
ned.keymap.set("my-compare", "h", "compare.with_head")
ned.keymap.set("my-compare", "r", "compare.with_revision")

-- Save the file and repeat the last compilation.
ned.keymap.set("global", "<f6>", function()
  ned.command.run "file.save"
  ned.command.run "compile.recompile"
end)
