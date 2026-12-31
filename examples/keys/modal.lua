-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- i starts typing, ESC goes back.

ned.opt.keys.scheme = "emacs"
-- Git status, folders, lists, agents and help use special state, where letters run commands.
ned.modal.initial_state { text = "normal", code = "normal" }

local normal = {
  h = "move.left", j = "move.down", k = "move.up", l = "move.right",
  i = "modal.insert", v = "mark.set", u = "undo.undo", p = "edit.yank",
  ["d d"] = "edit.kill_whole_line",
  [":"] = "command.execute",
  -- Without this, ESC in normal state waits for a second key
  ESC = "keyboard.quit_dwim",
  -- Other letters do nothing
  ["<remap> <edit.self_insert>"] = "undefined",
}

-- w moves by a word, d w deletes one
ned.command.define("user.delete_motion", {
  doc = "In normal state, delete from each cursor to where the motion lands.",
  internal = true,
  flags = { "requires_writable" },
  run = function(cx, motion)
    -- A count would jump to the old mark. Two universal prefixes set it here.
    local opts = cx.prefix_raw and { prefix = { 16 } }
    ned.command.run("mark.set", nil, opts)
    ned.command.run(motion)
    ned.command.run "edit.kill_region"
  end,
})

local motions = { w = "move.word_next_start", b = "move.word_previous_start", ["$"] = "move.line_end" }
for key, motion in pairs(motions) do
  normal[key] = motion
  normal["d " .. key] = { cmd = "user.delete_motion", args = { motion } }
end
ned.modal.keys("normal", normal)

-- When the terminal's line editor is unavailable, resume typing in the program.
ned.modal.keys("copy", {
  ["<remap> <modal.insert>"] = "terminal.char_mode",
  ["<remap> <modal.insert_replace>"] = "terminal.char_mode",
})

-- Space opens the same groups as M-m while in normal state.
ned.opt.keys.leader = "SPC"
ned.opt.keys.leader_states = { "normal" }
