-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

-- Everything after the leader is in this file. Each other file here belongs to the shared file with its name.

return {
  doc = "Modal keys for the Kinesis Advantage360 with a Gallium-like letter layout.",
  areas = require "ned.keys.areas",
  options = {
    ["keys.interrupt_keys"] = { "C-g", "C-t" },
    ["keys.fallbacks"] = { ["C-i"] = "TAB" },
    ["keys.leader_states"] = { "normal", "special" },
    ["keys.leader_alt"] = "M-m",
    ["keys.key_hints"] = false,
    ["prompt.inline_reveal"] = "typing",
    ["server.persistent"] = true,
    ["terminal.line_mode"] = true,
  },
  initial_states = {
    plain = "normal", text = "normal", code = "normal", ["help-page"] = "normal", ["message-log"] = "normal",
  },
  keymaps = {
    leader = {
      doc = "The leader uses `keys.leader` in normal and special states and `keys.leader_alt` elsewhere.",
    },
    ["leader.files"] = { doc = "Files." },
    ["leader.replace"] = { doc = "Replace." },
    ["leader.search"] = { doc = "Grep, imenu." },
    ["leader.compile"] = { doc = "Compile, shells, terminals." },
    ["leader.git"] = { doc = "Git." },
    ["leader.paths"] = { doc = "Paths, file diff." },
    ["leader.windows"] = { doc = "Windows." },
    ["leader.buffers"] = { doc = "Buffers." },
    ["leader.tabs"] = { doc = "Tabs." },
    ["leader.pins"] = { doc = "Pins." },
    ["leader.agents"] = { doc = "Agents." },
    ["surround-prefix"] = { doc = "Brackets and quotes." },
  },
  maps = {
    ["global-override"] = {
      ["C-d"] = ned.cmd.window.other,
      ["C-b"] = ned.cmd.popup.select,
      ["C-o"] = ned.cmd.file.recent,
      ["M-n"] = { cmd = ned.cmd.compile.project, when = "agents.outside_prompt" },
      ["M-r"] = ned.cmd.grep.project,
      ["M-t"] = ned.cmd.project.find_file,
      ["M-s"] = ned.cmd.file.find_project,
      ["M-o"] = ned.cmd.dir.zoxide,
    },

    leader = {
      ["o"] = ned.cmd.live.switch,
      ["l"] = ned.cmd.tab.switch,
      ["d"] = ned.cmd.dir.jump_dwim,
      ["c"] = ned.cmd.buffer.switch,
      ["b"] = ned.cmd.pin.jump,
      ["g"] = ned.cmd.git.status_pick,
      ["x"] = ned.cmd.modal.normal_toggle,
      ["w"] = ned.cmd.dir.or_file,
      ["DEL"] = ned.cmd.file.find,
      ["s"] = { keymap = "leader.files" },
      ["t"] = { keymap = "leader.replace" },
      ["r"] = { keymap = "leader.search" },
      ["n"] = { keymap = "leader.compile" },
      ["m"] = { keymap = "leader.git" },
      ["f"] = { keymap = "leader.paths" },
      ["h"] = { keymap = "leader.windows" },
      ["a"] = { keymap = "leader.buffers" },
      ["e"] = { keymap = "leader.tabs" },
      ["i"] = { keymap = "leader.pins" },
      ["z"] = { keymap = "leader.agents" },
    },

    ["leader.files"] = {
      ["f"] = ned.cmd.file.find_here,
      ["h"] = ned.cmd.file.find_project,
      ["a"] = ned.cmd.project.find_file,
      [","] = ned.cmd.lookup.executable,
      ["."] = ned.cmd.file.locate,
      ["/"] = ned.cmd.lookup.env,
    },

    ["leader.replace"] = {
      ["f"] = ned.cmd.replace.query,
      ["h"] = ned.cmd.replace.query_regexp,
      ["a"] = ned.cmd.replace.regexp,
      ["e"] = ned.cmd.cursors.regexp_mark,
    },

    ["leader.search"] = {
      ["f"] = ned.cmd.grep.here,
      ["h"] = ned.cmd.grep.project,
      ["a"] = ned.cmd.symbol.pick_project,
    },

    ["leader.compile"] = {
      ["f"] = ned.cmd.compile.here,
      ["o"] = ned.cmd.shell.async_here,
      ["h"] = ned.cmd.compile.project,
      ["a"] = ned.cmd.shell.async_project,
      ["e"] = ned.cmd.terminal.send_region,
      ["t"] = ned.cmd.terminal.switch,
      ["."] = ned.cmd.compile.recompile,
      ["j"] = ned.cmd.terminal.new_here,
      ["T"] = ned.cmd.terminal.send_target,
      ["s"] = ned.cmd.terminal.send,
      ["c"] = ned.cmd.terminal.to_compile,
    },

    ["leader.git"] = {
      ["o"] = ned.cmd.git.switch_repo,
      ["f"] = ned.cmd.git.file_dispatch,
      ["h"] = ned.cmd.git.dispatch,
      ["a"] = ned.cmd.git.status_dwim,
      ["e"] = ned.cmd.git.staging,
      ["l"] = ned.cmd.git.log,
      ["L"] = ned.cmd.git.log_file,
      ["t"] = ned.cmd.git.log_line,
      ["b"] = ned.cmd.git.branches_pick,
      ["z"] = ned.cmd.git.stash_pick,
      ["."] = ned.cmd.git.status_dwim,
      ["/"] = ned.cmd.git.find_file,
    },

    ["leader.paths"] = {
      ["r"] = ned.cmd.path.copy_name,
      ["t"] = ned.cmd.path.copy_dir,
      ["s"] = ned.cmd.path.copy_full,
      ["x"] = ned.cmd.compare.files,
    },

    ["leader.windows"] = {
      ["l"] = ned.cmd.window.kill_buffer_and_window,
      ["d"] = ned.cmd.window.delete_others,
      ["c"] = ned.cmd.window.delete,
      ["n"] = ned.cmd.window.balance,
      ["r"] = ned.cmd.window.rotate,
      ["t"] = ned.cmd.window.split_below,
      ["s"] = ned.cmd.window.split_right,
      ["m"] = ned.cmd.popup.toggle,
      ["q"] = ned.cmd.terminal.toggle,
      ["w"] = ned.cmd.window.swap,
      ["x"] = ned.cmd.popup.toggle_type,
    },

    ["leader.buffers"] = {
      ["h"] = ned.cmd.buffer.list,
      ["l"] = ned.cmd.buffer.kill,
      ["d"] = ned.cmd.buffer.kill_others,
      ["c"] = ned.cmd.buffer.kill_current,
      ["b"] = ned.cmd.buffer.kill_matching,
      ["n"] = ned.cmd.edit.align_regexp,
      ["r"] = ned.cmd.buffer.rename,
      ["g"] = ned.cmd.buffer.revert,
      ["x"] = ned.cmd.compare.buffers,
      ["m"] = ned.cmd.lua.eval_buffer,
      ["w"] = ned.cmd.lua.eval_region,
      ["a"] = ned.cmd.buffer.scratch,
    },

    ["leader.tabs"] = {
      ["d"] = ned.cmd.tab.close_others,
      ["c"] = ned.cmd.tab.close,
      ["r"] = ned.cmd.tab.rename,
    },

    ["leader.pins"] = {
      ["c"] = ned.cmd.pin.delete,
      ["r"] = ned.cmd.pin.rename,
      ["s"] = ned.cmd.pin.set,
      ["t"] = ned.cmd.pin.store,
    },

    ["leader.agents"] = {
      -- Starting and choosing
      ["f"] = ned.cmd.agents.new_here,
      ["h"] = ned.cmd.agents.new_project,
      ["t"] = ned.cmd.agents.new_worktree,
      ["/"] = ned.cmd.agents.resume,
      ["o"] = ned.cmd.agents.select,
      ["v"] = ned.cmd.agents.switch,
      ["."] = ned.cmd.agents.list,
      ["n"] = ned.cmd.agents.next_attention,
      ["g"] = ned.cmd.agents.next_waiting,

      -- Asking and sending
      ["a"] = ned.cmd.agents.ask,
      ["e"] = ned.cmd.agents.send,
      ["d"] = ned.cmd.agents.send_diagnostics,
      ["T"] = ned.cmd.agents.send_target,
      ["x"] = ned.cmd.agents.toggle_sharing,
      ["i"] = ned.cmd.agents.insert_reply,

      -- Answering and stopping
      ["y"] = ned.cmd.agents.allow,
      ["Y"] = ned.cmd.agents.allow_always,
      ["N"] = ned.cmd.agents.deny,
      ["c"] = ned.cmd.agents.cancel,
      ["l"] = ned.cmd.agents.kill,

      -- Reviewing
      ["r"] = ned.cmd.agents.review,
      ["m"] = ned.cmd.agents.git_status,
      ["s"] = ned.cmd.checkpoint.create,
      ["z"] = ned.cmd.checkpoint.list,

      -- Live
      ["w"] = ned.cmd.live.switch,
      ["p"] = ned.cmd.live.side,
      ["u"] = ned.cmd.live.side_focus,
      ["b"] = ned.cmd.live.back,
    },

    ["leader:terminal-input"] = {
      -- SPC reaches the groups of the leader that a, e, h and other keys cover here.
      ["SPC"] = { keymap = "leader" },
      ["C-t"] = ned.cmd.terminal.prefix_cancel,

      -- Reading the output, editing the command line
      ["x"] = ned.cmd.modal.normal_toggle,
      ["ESC"] = ned.cmd.terminal.copy_mode,
      ["["] = ned.cmd.terminal.copy_mode,
      ["N"] = { cmd = ned.cmd.terminal.copy_select, args = { "mark.set" } },
      ["p"] = { cmd = ned.cmd.terminal.copy_select, args = { "select.word" } },
      ["k"] = { cmd = ned.cmd.terminal.copy_select, args = { "select.line" } },
      ["v"] = { cmd = ned.cmd.terminal.copy_select, args = { "select.rectangle_toggle" } },
      ["i"] = ned.cmd.terminal.edit_input,

      -- Copying
      ["y"] = ned.cmd.terminal.copy_output,
      ["Y"] = { cmd = ned.cmd.terminal.copy_output, args = { "command" } },
      ["a a"] = ned.cmd.terminal.screen_to_buffer,
      ["a e"] = ned.cmd.terminal.history_to_buffer,
      ["a ESC"] = ned.cmd.terminal.prefix_cancel,
      ["a C-t"] = ned.cmd.terminal.prefix_cancel,

      -- Terminals and tabs
      ["o"] = ned.cmd.terminal.switch,
      ["w"] = ned.cmd.terminal.switch,
      ["-"] = ned.cmd.terminal.cd_previous,
      ["e t"] = ned.cmd.terminal.new_tab,
      ["e r"] = ned.cmd.buffer.rename,
      ["e c"] = ned.cmd.tab.close,
      ["e d"] = ned.cmd.tab.close_others,
      ["e ESC"] = ned.cmd.terminal.prefix_cancel,
      ["e C-t"] = ned.cmd.terminal.prefix_cancel,

      -- Windows
      ["h s"] = { cmd = ned.cmd.terminal.split, args = { "right" } },
      ["h t"] = { cmd = ned.cmd.terminal.split, args = { "below" } },
      ["h w"] = ned.cmd.terminal.zoom,
      ["h c"] = ned.cmd.window.delete,
      ["h d"] = ned.cmd.window.delete_others,
      ["h n"] = ned.cmd.window.balance,
      ["h r"] = ned.cmd.window.rotate,
      ["h q"] = ned.cmd.terminal.toggle,
      ["h ESC"] = ned.cmd.terminal.prefix_cancel,
      ["h C-t"] = ned.cmd.terminal.prefix_cancel,

      -- Sending a key to the program
      ["C-q"] = ned.cmd.terminal.send_quoted,
      ["C-a"] = { cmd = ned.cmd.terminal.send, args = { "C-a" } },
      ["C-d"] = { cmd = ned.cmd.terminal.send, args = { "C-d" } },
      ["C-e"] = { cmd = ned.cmd.terminal.send, args = { "C-e" } },
      ["C-s"] = { cmd = ned.cmd.terminal.send, args = { "C-s" } },
      ["C-u"] = { cmd = ned.cmd.terminal.send, args = { "C-u" } },
      ["M-a"] = { cmd = ned.cmd.terminal.send, args = { "M-a" } },
      ["M-e"] = { cmd = ned.cmd.terminal.send, args = { "M-e" } },
      ["M-m"] = { cmd = ned.cmd.terminal.send, args = { "M-m" } },
      ["M-x"] = { cmd = ned.cmd.terminal.send, args = { "M-x" } },

      -- "prefixed" swaps which keys go to ned and which go to the program.
      ["M-o"] = { cmd = ned.cmd.terminal.reserved_chord, args = { "M-o", "prefixed" } },
      ["M-r"] = { cmd = ned.cmd.terminal.reserved_chord, args = { "M-r", "prefixed" } },
      ["M-s"] = { cmd = ned.cmd.terminal.reserved_chord, args = { "M-s", "prefixed" } },
      ["M-t"] = { cmd = ned.cmd.terminal.reserved_chord, args = { "M-t", "prefixed" } },
    },
  },
}
