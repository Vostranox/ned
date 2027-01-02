-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Save as keys/my-scheme.lua in your configuration directory.
-- Set ned.opt.keys.scheme = "my-scheme" in init.lua.

return {
  inherits = "emacs",
  -- The titles of your own groups, for the key hints
  keymaps = {
    ["my-compare"] = { doc = "Compare." },
  },
  maps = {
    global = {
      ["<f5>"] = ned.cmd.file.recent,
      ["C-z"] = false,
    },
    -- A new group after the leader, and one key more in an existing group
    leader = {
      v = { keymap = "my-compare" },
    },
    ["my-compare"] = {
      h = ned.cmd.compare.with_head,
      r = ned.cmd.compare.with_revision,
    },
    ["leader.agents"] = {
      S = ned.cmd.agents.send_target,
    },
    -- Keys of the normal state, if you start in it (below)
    normal = {
      h = ned.cmd.move.left, j = ned.cmd.move.down, k = ned.cmd.move.up, l = ned.cmd.move.right,
      i = ned.cmd.modal.insert,
      ESC = ned.cmd.keyboard.quit_dwim,
      ["<remap> <edit.self_insert>"] = "undefined",
    },
  },
  -- Uncomment to start in normal state. ESC returns to it.
  -- initial_states = { text = "normal", code = "normal" },
}
