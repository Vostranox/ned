-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

return {
  ["terminal-input"] = {
    ["C-a"] = { cmd = ned.cmd.terminal.send, args = { "<down>" }, when = "terminal.program_keeps" },
    ["C-d"] = { cmd = ned.cmd.window.other, when = "terminal.program_keeps" },
    ["C-e"] = { cmd = ned.cmd.terminal.send, args = { "<up>" }, when = "terminal.program_keeps" },
    ["C-s"] = { cmd = ned.cmd.terminal.copy_mode, when = "terminal.program_keeps" },
    ["C-u"] = { cmd = ned.cmd.terminal.paste_clipboard, when = "terminal.program_keeps" },
    ["M-,"] = ned.cmd.terminal.cd_to_editor,
    ["M-a"] = { cmd = ned.cmd.terminal.next, when = "terminal.program_keeps" },
    ["M-e"] = { cmd = ned.cmd.terminal.previous, when = "terminal.program_keeps" },
    -- terminal.char_reserved decides which of these keys ned handles.
    ["M-o"] = { cmd = ned.cmd.terminal.reserved_chord, args = { "M-o" }, when = "terminal.program_keeps" },
    ["M-r"] = { cmd = ned.cmd.terminal.reserved_chord, args = { "M-r" }, when = "terminal.program_keeps" },
    ["M-s"] = { cmd = ned.cmd.terminal.reserved_chord, args = { "M-s" }, when = "terminal.program_keeps" },
    ["M-t"] = { cmd = ned.cmd.terminal.reserved_chord, args = { "M-t" }, when = "terminal.program_keeps" },
  },

  ["terminal-copy"] = {
    -- Without OSC 133 prompt marks, the normal state's keys work.
    ["#"] = { cmd = ned.cmd.terminal.select_output, when = "terminal.prompts_marked" },
    ["$"] = { cmd = ned.cmd.terminal.select_command, when = "terminal.prompts_marked" },
    [";"] = { cmd = ned.cmd.terminal.select_command, when = "terminal.prompts_marked" },
    [","] = { cmd = ned.cmd.terminal.prompt_next, when = "terminal.prompts_marked" },
    ["."] = { cmd = ned.cmd.terminal.prompt_previous, when = "terminal.prompts_marked" },
    ["<"] = ned.cmd.terminal.space_word_forward,
    [">"] = ned.cmd.terminal.space_word_backward,
    ["<backspace>"] = ned.cmd.terminal.preview_link,
    ["l"] = ned.cmd.terminal.copy_region,
    ["C-l"] = ned.cmd.terminal.copy_region,
    ["u"] = ned.cmd.terminal.paste_kill,
    ["C-u"] = ned.cmd.terminal.paste_kill,
    ["M-a"] = ned.cmd.terminal.next,
    ["M-e"] = ned.cmd.terminal.previous,
    ["C-t"] = ned.cmd.terminal.char_mode,
    -- While ned edits the command line, the normal state's insert keys work.
    ["?"] = { cmd = ned.cmd.terminal.char_mode, when = "terminal.no_line_hold" },
    ["s"] = { cmd = ned.cmd.terminal.char_mode, when = "terminal.no_line_hold" },
    ["t"] = { cmd = ned.cmd.terminal.char_mode, when = "terminal.no_line_hold" },
  },
}
