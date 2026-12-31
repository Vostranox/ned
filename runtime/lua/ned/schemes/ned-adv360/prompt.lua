-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local function pivot(cmd, carry)
  return { cmd = ned.cmd.prompt.pivot, args = { { cmd = cmd, carry = carry } } }
end

return {
  prompt = {
    ["C-l"] = ned.cmd.edit.copy_region,
    ["C-d"] = ned.cmd.window.other,
    ["C-r"] = ned.cmd.prompt.history_pick,
    ["C-o"] = pivot("file.recent"),
    ["C-h"] = ned.cmd.select.word,
    ["M-,"] = ned.cmd.prompt.pivot_dirs,
    ["M-r"] = pivot("grep.project"),
    ["M-s"] = pivot("file.find_project"),
    ["M-t"] = pivot("project.find_file", "async_terms"),
    ["M-o"] = pivot("dir.zoxide"),
    ["M-a"] = ned.cmd.prompt.export,
    ["M-."] = ned.cmd.prompt.pivot_root,
    ["M-<"] = ned.cmd.move.buffer_end,
    ["M->"] = ned.cmd.prompt.input_start,
    ["C-M-a"] = ned.cmd.move.buffer_end,
    ["C-M-e"] = ned.cmd.prompt.input_start,
    ["C-x b"] = pivot("buffer.switch"),
    ["<backspace>"] = ned.cmd.edit.delete_backward_dwim,
    ["<remap> <move.down>"] = ned.cmd.prompt.next_line_or_history,
    ["<remap> <move.up>"] = ned.cmd.prompt.previous_line_or_history,
  },

  ["prompt:shell-command"] = {
    ["C-a"] = ned.cmd.prompt.history_next_or_clear,
    ["C-e"] = ned.cmd.prompt.history_previous,
    -- Compile and async shell prompts have their own directory keys.
    ["M-,"] = false,
    ["M-."] = false,
  },

  ["prompt:compile-command"] = {
    ["M-,"] = ned.cmd.compile.prompt_dir,
    ["M-d"] = false,
  },

  ["prompt:background-command"] = {
    ["M-,"] = ned.cmd.shell.prompt_dir,
    ["M-d"] = false,
  },

  picker = {
    ["<left>"] = ned.cmd.move.left,
    ["<right>"] = ned.cmd.move.right,
    ["C-f"] = ned.cmd.prompt.layout_toggle,
  },

  ["picker:live"] = {
    ["M-RET"] = ned.cmd.live.actions,
    ["M-s"] = ned.cmd.live.send_selection,
    ["M-l"] = ned.cmd.live.copy_output,
  },
}
