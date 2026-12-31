-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local function browsing(cmd)
  return { cmd = cmd, when = "list.browsing" }
end

-- Turns a command off on these keys only. Its other keys and a user's own command on these keys still work.
local function block_on(...)
  local keys = {}
  for _, key in ipairs { ... } do
    keys[key] = true
  end
  return { cmd = "undefined", when = function(ctx) return keys[ctx.keys] end }
end

local edit_input = { cmd = ned.cmd.terminal.edit_input, args = { "insert" }, when = "terminal.line_at_point" }

return {
  doc = "Type right away with Emacs keys. Use the leader for ned's tools.",
  areas = require "ned.keys.areas",
  options = {
    ["keys.leader_states"] = {},
    ["keys.key_hints"] = true,
    ["keys.leader_alt"] = "M-m",
    ["cursor.shape"] = "bar",
    ["keys.fallbacks"] = {
      ["C-m"] = "RET", ["C-i"] = "TAB", ["C-["] = "ESC", ["C-M-m"] = "M-RET", ["C-M-i"] = "M-TAB",
    },
  },
  keymaps = {
    ["leader.agents"] = { doc = "Agents." },
    ["leader.buffers"] = { doc = "Buffers." },
    ["leader.compile"] = { doc = "Compile." },
    ["leader.cursors"] = { doc = "Cursors." },
    ["leader.dirs"] = { doc = "Folders." },
    ["leader.edit"] = { doc = "Edit." },
    ["leader.files"] = { doc = "Files." },
    ["leader.git"] = { doc = "Git." },
    ["leader.live"] = { doc = "Live." },
    ["leader.pins"] = { doc = "Pins." },
    ["leader.project"] = { doc = "Project." },
    ["leader.replace"] = { doc = "Replace." },
    ["leader.search"] = { doc = "Search." },
    ["leader.terminals"] = { doc = "Terminals." },
    ["leader.terminals:terminal-input"] = { doc = "Terminals.", parents = { "leader.terminals" } },
    ["leader.windows"] = { doc = "Windows." },
  },
  repeats = {
    {
      ["+"] = ned.cmd.ui.text_scale_adjust,
      ["-"] = ned.cmd.ui.text_scale_adjust,
      ["0"] = ned.cmd.ui.text_scale_adjust,
      ["="] = ned.cmd.ui.text_scale_adjust,
    },
    {
      ["M-n"] = ned.cmd.locus.next,
      ["M-p"] = ned.cmd.locus.previous,
      ["n"] = ned.cmd.locus.next,
      ["p"] = ned.cmd.locus.previous,
    },
    {
      ["U"] = ned.cmd.cursors.unmark_previous,
      ["n"] = ned.cmd.cursors.skip_next,
      ["p"] = ned.cmd.cursors.skip_previous,
      ["u"] = ned.cmd.cursors.unmark_next,
    },
  },
  maps = {
    ------------------------------------------------------------
    -- Everywhere

    global = {
      -- Moving
      ["C-f"] = ned.cmd.move.right,
      ["C-b"] = ned.cmd.move.left,
      ["C-n"] = ned.cmd.move.down,
      ["C-p"] = ned.cmd.move.up,
      ["C-a"] = ned.cmd.move.line_start,
      ["C-e"] = ned.cmd.move.line_end,
      ["M-m"] = ned.cmd.move.indentation, -- if keys.leader_alt is another key
      ["M-f"] = ned.cmd.move.word_forward,
      ["M-b"] = ned.cmd.move.word_backward,
      ["C-<right>"] = ned.cmd.move.word_forward,
      ["C-<left>"] = ned.cmd.move.word_backward,
      ["M-<right>"] = ned.cmd.move.word_forward,
      ["M-<left>"] = ned.cmd.move.word_backward,
      ["ESC <right>"] = ned.cmd.move.word_forward,
      ["ESC <left>"] = ned.cmd.move.word_backward,
      ["M-}"] = ned.cmd.move.paragraph_forward,
      ["M-{"] = ned.cmd.move.paragraph_backward,
      ["C-<down>"] = ned.cmd.move.paragraph_forward,
      ["C-<up>"] = ned.cmd.move.paragraph_backward,
      ["M-<"] = ned.cmd.move.buffer_start,
      ["M->"] = ned.cmd.move.buffer_end,
      ["C-<home>"] = ned.cmd.move.buffer_start,
      ["C-<end>"] = ned.cmd.move.buffer_end,
      ["M-g g"] = ned.cmd["goto"].line,
      ["M-g M-g"] = ned.cmd["goto"].line,

      -- By expression, bracket and definition
      ["C-M-f"] = ned.cmd.move.expression_forward,
      ["C-M-b"] = ned.cmd.move.expression_backward,
      ["C-M-<right>"] = ned.cmd.move.expression_forward,
      ["C-M-<left>"] = ned.cmd.move.expression_backward,
      ["ESC C-<right>"] = ned.cmd.move.expression_forward,
      ["ESC C-<left>"] = ned.cmd.move.expression_backward,
      ["C-M-n"] = ned.cmd.move.group_forward,
      ["C-M-p"] = ned.cmd.move.group_backward,
      ["C-M-d"] = ned.cmd.move.group_in,
      ["C-M-u"] = ned.cmd.move.group_out,
      ["C-M-<down>"] = ned.cmd.move.group_in,
      ["C-M-<up>"] = ned.cmd.move.group_out,
      ["ESC C-<down>"] = ned.cmd.move.group_in,
      ["ESC C-<up>"] = ned.cmd.move.group_out,
      ["C-M-a"] = ned.cmd.move.definition_start,
      ["C-M-e"] = ned.cmd.move.definition_end,
      ["C-M-<home>"] = ned.cmd.move.definition_start,
      ["C-M-<end>"] = ned.cmd.move.definition_end,
      ["ESC C-<home>"] = ned.cmd.move.definition_start,
      ["ESC C-<end>"] = ned.cmd.move.definition_end,

      -- Scrolling
      ["C-v"] = ned.cmd.view.page_down,
      ["M-v"] = ned.cmd.view.page_up,
      ["C-l"] = ned.cmd.view.recenter_cycle,
      ["C-x <"] = ned.cmd.view.scroll_left,
      ["C-x >"] = ned.cmd.view.scroll_right,
      ["C-<next>"] = ned.cmd.view.scroll_left,
      ["C-<prior>"] = ned.cmd.view.scroll_right,
      ["C-x x t"] = ned.cmd.view.toggle_truncate_lines,

      -- Selecting
      ["C-SPC"] = ned.cmd.mark.set,
      ["C-@"] = ned.cmd.mark.set,
      ["C-x C-x"] = ned.cmd.mark.exchange,
      ["M-@"] = ned.cmd.select.word,
      ["M-h"] = ned.cmd.select.paragraph,
      ["C-x h"] = ned.cmd.select.buffer,
      ["C-M-h"] = ned.cmd.select.definition,
      ["C-M-SPC"] = ned.cmd.select.expression,
      ["C-M-@"] = ned.cmd.select.expression,
      -- Each repeat takes the next enclosing pair.
      ["C-="] = { cmd = ned.cmd.select.match_around, args = { "m" } },
      ["C-x SPC"] = ned.cmd.select.rectangle_toggle,
      ["C-x C-SPC"] = ned.cmd.mark.pick_global,
      ["C-x C-@"] = ned.cmd.mark.pick_global,
      ["M-g m"] = ned.cmd.mark.pick,
      ["M-g k"] = ned.cmd.mark.pick_global,

      -- Cutting, copying and pasting
      ["C-w"] = ned.cmd.edit.kill_region,
      ["M-w"] = ned.cmd.edit.copy_region,
      ["C-y"] = ned.cmd.edit.yank,
      ["M-y"] = ned.cmd.edit.yank_pop,
      ["S-<delete>"] = ned.cmd.edit.kill_region,
      ["C-<insert>"] = ned.cmd.edit.copy_region,
      ["S-<insert>"] = ned.cmd.edit.yank,
      ["C-k"] = ned.cmd.edit.kill_line,
      ["C-S-<backspace>"] = ned.cmd.edit.kill_whole_line,
      ["M-d"] = ned.cmd.edit.kill_word,
      ["C-<delete>"] = ned.cmd.edit.kill_word,
      ["M-DEL"] = ned.cmd.edit.kill_word_backward,
      ["M-<backspace>"] = ned.cmd.edit.kill_word_backward,
      ["C-<backspace>"] = ned.cmd.edit.kill_word_backward,
      ["M-z"] = ned.cmd.edit.zap_to_char,
      ["C-M-k"] = ned.cmd.edit.kill_expression,
      ["C-M-<backspace>"] = ned.cmd.edit.kill_expression_backward,
      ["C-M-<delete>"] = ned.cmd.edit.kill_expression_backward,
      ["ESC C-<backspace>"] = ned.cmd.edit.kill_expression_backward,
      ["ESC C-<delete>"] = ned.cmd.edit.kill_expression_backward,

      -- Lines and blanks
      ["RET"] = ned.cmd.edit.electric_newline,
      -- With electric indentation on, Return indents and C-j inserts a plain newline.
      ["C-j"] = ned.cmd.edit.newline,
      ["M-j"] = ned.cmd.edit.electric_newline,
      ["C-M-j"] = ned.cmd.edit.electric_newline,
      ["C-o"] = ned.cmd.edit.open_line,
      ["M-^"] = ned.cmd.edit.join_previous,
      ["M-i"] = ned.cmd.edit.tab_to_tab_stop,
      ["C-M-\\"] = ned.cmd.edit.indent_region,
      ["C-x TAB"] = ned.cmd.edit.indent_rigidly,
      ["C-d"] = ned.cmd.edit.delete_char,
      ["M-\\"] = ned.cmd.edit.delete_horizontal_space,
      ["M-SPC"] = ned.cmd.edit.cycle_spacing,
      ["M-q"] = ned.cmd.edit.fill_paragraph,
      ["M-;"] = ned.cmd.edit.comment_dwim,
      ["C-x C-;"] = ned.cmd.edit.comment_line,

      -- Changing text
      ["C-q"] = ned.cmd.edit.insert_next_key,
      ["C-t"] = ned.cmd.edit.transpose_chars,
      ["M-t"] = ned.cmd.edit.transpose_words,
      ["M-c"] = ned.cmd.case.capitalize_word,
      ["M-l"] = ned.cmd.case.downcase_word,
      ["M-u"] = ned.cmd.case.upcase_word,
      ["C-x C-l"] = ned.cmd.case.downcase_region,
      ["C-x C-u"] = ned.cmd.case.upcase_region,
      ["M-="] = ned.cmd.edit.count_words,

      -- Undo, repeat and counts
      ["C-/"] = ned.cmd.undo.undo,
      ["C-_"] = ned.cmd.undo.undo,
      ["C-x u"] = ned.cmd.undo.undo,
      ["C-?"] = ned.cmd.undo.redo,
      ["C-M-_"] = ned.cmd.undo.redo,
      ["C-x z"] = ned.cmd.command["repeat"],
      ["C-u"] = ned.cmd.prefix.universal,
      ["C--"] = ned.cmd.prefix.negative,
      ["M--"] = ned.cmd.prefix.negative,
      ["C-M--"] = ned.cmd.prefix.negative,
      ["C-0"] = ned.cmd.prefix.digit, ["M-0"] = ned.cmd.prefix.digit, ["C-M-0"] = ned.cmd.prefix.digit,
      ["C-1"] = ned.cmd.prefix.digit, ["M-1"] = ned.cmd.prefix.digit, ["C-M-1"] = ned.cmd.prefix.digit,
      ["C-2"] = ned.cmd.prefix.digit, ["M-2"] = ned.cmd.prefix.digit, ["C-M-2"] = ned.cmd.prefix.digit,
      ["C-3"] = ned.cmd.prefix.digit, ["M-3"] = ned.cmd.prefix.digit, ["C-M-3"] = ned.cmd.prefix.digit,
      ["C-4"] = ned.cmd.prefix.digit, ["M-4"] = ned.cmd.prefix.digit, ["C-M-4"] = ned.cmd.prefix.digit,
      ["C-5"] = ned.cmd.prefix.digit, ["M-5"] = ned.cmd.prefix.digit, ["C-M-5"] = ned.cmd.prefix.digit,
      ["C-6"] = ned.cmd.prefix.digit, ["M-6"] = ned.cmd.prefix.digit, ["C-M-6"] = ned.cmd.prefix.digit,
      ["C-7"] = ned.cmd.prefix.digit, ["M-7"] = ned.cmd.prefix.digit, ["C-M-7"] = ned.cmd.prefix.digit,
      ["C-8"] = ned.cmd.prefix.digit, ["M-8"] = ned.cmd.prefix.digit, ["C-M-8"] = ned.cmd.prefix.digit,
      ["C-9"] = ned.cmd.prefix.digit, ["M-9"] = ned.cmd.prefix.digit, ["C-M-9"] = ned.cmd.prefix.digit,

      -- Several cursors
      ["C->"] = ned.cmd.cursors.mark_next,
      ["C-<"] = ned.cmd.cursors.mark_previous,
      ["C-c C-<"] = ned.cmd.cursors.mark_all_dwim,
      ["C-S-c C-S-c"] = ned.cmd.cursors.line_starts,

      -- Rectangles
      ["C-x r k"] = ned.cmd.edit.kill_rectangle,
      ["C-x r d"] = ned.cmd.edit.delete_rectangle,
      ["C-x r c"] = ned.cmd.edit.clear_rectangle,
      ["C-x r o"] = ned.cmd.edit.open_rectangle,
      ["C-x r t"] = ned.cmd.edit.string_rectangle,
      ["C-x r M-w"] = ned.cmd.edit.copy_rectangle,
      -- The usual yank command also restores rectangles.
      ["C-x r y"] = ned.cmd.edit.yank,

      -- Pins
      ["C-x r SPC"] = { cmd = ned.cmd.pin.store, args = { "point" } },
      ["C-x r C-SPC"] = { cmd = ned.cmd.pin.store, args = { "point" } },
      ["C-x r C-@"] = { cmd = ned.cmd.pin.store, args = { "point" } },
      ["C-x r s"] = { cmd = ned.cmd.pin.store, args = { "text" } },
      ["C-x r x"] = { cmd = ned.cmd.pin.store, args = { "text" } },
      ["C-x r r"] = { cmd = ned.cmd.pin.store, args = { "rectangle" } },
      ["C-x r j"] = { cmd = ned.cmd.pin.jump, args = { "register" } },
      ["C-x r g"] = { cmd = ned.cmd.pin.jump, args = { "register" } },
      ["C-x r i"] = { cmd = ned.cmd.pin.jump, args = { "register" } },
      ["C-x r m"] = ned.cmd.pin.set,
      ["C-x r b"] = ned.cmd.pin.list,
      ["C-x r l"] = ned.cmd.pin.list,

      -- Searching and replacing
      ["C-s"] = ned.cmd.search.forward,
      ["C-r"] = ned.cmd.search.backward,
      ["C-M-s"] = { cmd = ned.cmd.search.forward, args = { true } },
      ["C-M-r"] = { cmd = ned.cmd.search.backward, args = { true } },
      ["M-s l"] = ned.cmd.search.lines,
      ["M-s o"] = ned.cmd.search.lines,
      ["M-%"] = ned.cmd.replace.query,
      ["C-M-%"] = ned.cmd.replace.query_regexp,
      ["M-s g"] = ned.cmd.grep.here,
      ["M-s r"] = ned.cmd.grep.project,
      ["M-s d"] = ned.cmd.file.find_here,
      ["M-s c"] = ned.cmd.file.locate,

      -- Code and places
      ["M-TAB"] = ned.cmd.complete.at_point,
      ["M-."] = ned.cmd.symbol.definition,
      ["C-x 4 ."] = ned.cmd.symbol.definition_other_window,
      ["M-?"] = ned.cmd.symbol.references,
      ["C-M-."] = ned.cmd.symbol.search,
      ["M-g i"] = ned.cmd.symbol.pick_project,
      ["M-g I"] = ned.cmd.symbol.pick_project,
      ["M-g o"] = ned.cmd.outline.pick,
      -- "lookup" skips ordinary cursor movements.
      ["M-,"] = { cmd = ned.cmd.jump.back, args = { "lookup" } },
      ["C-M-,"] = { cmd = ned.cmd.jump.forward, args = { "lookup" } },
      ["C-."] = ned.cmd.act.at_point,
      ["M-g f"] = ned.cmd.lsp.diagnostics_pick,
      -- After these, n and p type.
      ["M-g n"] = { cmd = ned.cmd.locus.next, repeats = false },
      ["M-g p"] = { cmd = ned.cmd.locus.previous, repeats = false },
      ["M-g M-n"] = { cmd = ned.cmd.locus.next, repeats = false },
      ["M-g M-p"] = { cmd = ned.cmd.locus.previous, repeats = false },
      ["C-x `"] = { cmd = ned.cmd.locus.next, repeats = false },

      -- Files
      ["C-x C-f"] = ned.cmd.file.find,
      ["C-x C-r"] = ned.cmd.file.find_read_only,
      ["C-x 4 f"] = ned.cmd.file.find_other_window,
      ["C-x 4 C-f"] = ned.cmd.file.find_other_window,
      ["C-x 4 r"] = ned.cmd.file.find_read_only_other_window,
      ["C-x C-s"] = ned.cmd.file.save,
      ["C-x s"] = ned.cmd.file.save_some,
      ["C-x C-w"] = ned.cmd.file.write,
      ["C-x d"] = ned.cmd.dir.open,
      ["C-x C-d"] = ned.cmd.dir.open,
      ["C-x 4 d"] = ned.cmd.file.find_directory_other_window,
      ["C-x C-j"] = ned.cmd.dir.or_file,
      ["C-x x @"] = ned.cmd.file.sudo_edit,
      ["C-x RET f"] = ned.cmd.file.set_encoding,
      ["C-x RET r"] = ned.cmd.file.reopen_with_encoding,

      -- Buffers
      ["C-x b"] = ned.cmd.buffer.switch,
      ["C-x 4 b"] = ned.cmd.buffer.switch_other_window,
      ["C-x 4 C-o"] = ned.cmd.buffer.display,
      ["C-x C-b"] = ned.cmd.buffer.list,
      ["C-x k"] = ned.cmd.buffer.kill,
      ["C-x <left>"] = ned.cmd.buffer.previous,
      ["C-x <right>"] = ned.cmd.buffer.next,
      ["C-x C-<left>"] = ned.cmd.buffer.previous,
      ["C-x C-<right>"] = ned.cmd.buffer.next,
      ["C-x C-q"] = ned.cmd.buffer.read_only_toggle,
      ["C-x x g"] = ned.cmd.buffer.revert,
      ["C-x x r"] = ned.cmd.buffer.rename,

      -- Windows
      ["C-x o"] = ned.cmd.window.other,
      ["C-x 0"] = ned.cmd.window.delete,
      ["C-x 1"] = ned.cmd.window.delete_others,
      ["C-x 2"] = ned.cmd.window.split_below,
      ["C-x 3"] = ned.cmd.window.split_right,
      ["C-x +"] = ned.cmd.window.balance,
      ["C-x ^"] = ned.cmd.window.enlarge,
      ["C-x {"] = ned.cmd.window.shrink_horizontally,
      ["C-x }"] = ned.cmd.window.enlarge_horizontally,
      ["C-x 4 0"] = ned.cmd.window.kill_buffer_and_window,
      ["C-x O"] = ned.cmd.window.previous,
      ["M-o"] = ned.cmd.window.other,
      ["C-x w q"] = ned.cmd.window.quit,
      ["C-x w s"] = ned.cmd.window.side_toggle,
      ["C-x w r <right>"] = ned.cmd.window.rotate,
      ["C-x w ^ f"] = ned.cmd.window.pop_out,

      -- Tabs
      ["C-x t 2"] = ned.cmd.tab.new,
      ["C-x t 0"] = ned.cmd.tab.close,
      ["C-x t 1"] = ned.cmd.tab.close_others,
      ["C-x t o"] = ned.cmd.tab.next,
      ["C-x t O"] = ned.cmd.tab.previous,
      ["C-x t RET"] = ned.cmd.tab.switch,
      ["C-x t r"] = ned.cmd.tab.rename,

      -- Frames
      ["C-x 5 2"] = ned.cmd.frame.new,
      ["C-x 5 0"] = ned.cmd.frame.delete,
      ["C-x 5 o"] = ned.cmd.frame.other,
      ["C-x 5 P"] = ned.cmd.window.pop_out,
      ["C-x 5 i"] = ned.cmd.window.pop_in,
      ["C-z"] = ned.cmd.frame.suspend,
      ["C-x C-z"] = ned.cmd.frame.suspend,

      -- The project
      ["C-x p p"] = ned.cmd.project.switch,
      ["C-x p f"] = ned.cmd.project.find_file,
      ["C-x p D"] = ned.cmd.file.find_root,
      ["C-x p g"] = ned.cmd.grep.project,
      ["C-x p c"] = ned.cmd.compile.project,
      ["C-x p !"] = ned.cmd.shell.async_project,
      ["C-x p &"] = ned.cmd.shell.async_project,
      ["C-x p s"] = ned.cmd.terminal.toggle,
      ["C-x p v"] = ned.cmd.git.status,

      -- Git
      ["C-x g"] = ned.cmd.git.status_dwim,
      ["C-x v v"] = ned.cmd.git.file_dispatch,
      ["C-x v d"] = ned.cmd.git.status,
      ["C-x v ="] = ned.cmd.git.diff_buffer_file,
      ["C-x v D"] = ned.cmd.git.diff_worktree,
      ["C-x v l"] = ned.cmd.git.log_buffer_file,
      ["C-x v L"] = ned.cmd.git.log_current,
      ["C-x v b L"] = ned.cmd.git.log_other,
      ["C-x v h"] = ned.cmd.git.log_trace,
      ["C-x v g"] = ned.cmd.git.blame_toggle,
      ["C-x v ~"] = ned.cmd.git.find_file,
      ["C-x v i"] = ned.cmd.git.file_stage,
      ["C-x v u"] = ned.cmd.git.file_restore,
      ["C-x v @"] = ned.cmd.git.file_restore,
      ["C-x v x"] = ned.cmd.git.file_delete,
      ["C-x v R"] = ned.cmd.git.file_rename,
      ["C-x v G"] = ned.cmd.git.gitignore,
      ["C-x v r"] = ned.cmd.git.checkout,
      ["C-x v b s"] = ned.cmd.git.branches_pick,
      ["C-x v b c"] = ned.cmd.git.branch_create,
      ["C-x v m"] = ned.cmd.git.merge_plain,
      ["C-x v s"] = ned.cmd.git.tag_create,
      ["C-x v +"] = ned.cmd.git.pull,
      ["C-x v P"] = ned.cmd.git.push,
      ["C-x v w c"] = ned.cmd.git.worktree_checkout,
      ["C-x v w x"] = ned.cmd.git.worktree_delete,
      ["C-x v w R"] = ned.cmd.git.worktree_move,

      -- Macros
      ["<f3>"] = ned.cmd.macro.start,
      ["<f4>"] = ned.cmd.macro.end_or_call,
      ["C-x ("] = ned.cmd.macro.start,
      ["C-x )"] = ned.cmd.macro["end"],
      ["C-x e"] = ned.cmd.macro.call,
      ["C-x C-k s"] = ned.cmd.macro.start,
      ["C-x C-k C-s"] = ned.cmd.macro.start,
      ["C-x C-k C-k"] = ned.cmd.macro.end_or_call,
      ["C-x C-k e"] = ned.cmd.macro.edit,
      ["C-x C-k C-e"] = ned.cmd.macro.edit,
      ["C-x C-k RET"] = ned.cmd.macro.edit,
      ["C-x C-k n"] = ned.cmd.macro.name,
      ["C-x C-k b"] = ned.cmd.macro.bind,
      ["C-x C-k C-n"] = ned.cmd.macro.ring_next,
      ["C-x C-k C-p"] = ned.cmd.macro.ring_previous,

      -- Commands and help
      ["M-X"] = ned.cmd.command.execute,
      ["C-x ESC ESC"] = ned.cmd.command.history_pick,
      ["C-x M-:"] = ned.cmd.command.history_pick,
      ["ESC ESC ESC"] = ned.cmd.keyboard.quit_dwim,
      ["M-:"] = ned.cmd.lua.eval_expression,
      ["ESC M-:"] = ned.cmd.lua.eval_expression,
      ["C-x C-e"] = ned.cmd.lua.eval_last,
      ["M-!"] = ned.cmd.shell.async_here,
      ["M-&"] = ned.cmd.shell.async_here,
      ["C-h"] = { keymap = "help-prefix" },
      ["C-x ="] = ned.cmd.help.describe_position,

      -- Text size
      ["C-x C-+"] = ned.cmd.ui.text_scale_adjust,
      ["C-x C-="] = ned.cmd.ui.text_scale_adjust,
      ["C-x C--"] = ned.cmd.ui.text_scale_adjust,
      ["C-x C-0"] = ned.cmd.ui.text_scale_adjust,
      ["C-x C-M-+"] = ned.cmd.ui.text_scale_adjust,
      ["C-x C-M-="] = ned.cmd.ui.text_scale_adjust,
      ["C-x C-M--"] = ned.cmd.ui.text_scale_adjust,
      ["C-x C-M-0"] = ned.cmd.ui.text_scale_adjust,
    },

    ------------------------------------------------------------
    -- Help and the leader

    ["help-prefix"] = {
      ["<f1>"] = ned.cmd.help.help,
      ["C-h"] = ned.cmd.help.help,
      ["F"] = ned.cmd.help.describe_command,
      ["K"] = ned.cmd.help.describe_key,
      ["R"] = { cmd = ned.cmd.help.search, args = { "guides" } },
      ["S"] = ned.cmd.help.search,
      ["d"] = ned.cmd.help.search,
      ["r"] = { cmd = ned.cmd.help.show, args = { "guide", "index" } },
      ["t"] = { cmd = ned.cmd.help.show, args = { "guide", "index" } },
    },

    leader = {
      ["/"] = ned.cmd.grep.project,
      ["SPC"] = ned.cmd.file.find_project,
      ["["] = ned.cmd.move.symbol_backward,
      ["]"] = ned.cmd.move.symbol_forward,
      ["a"] = { keymap = "leader.agents" },
      ["b"] = { keymap = "leader.buffers" },
      ["c"] = { keymap = "leader.compile" },
      ["d"] = { keymap = "leader.dirs" },
      ["e"] = { keymap = "leader.edit" },
      ["f"] = { keymap = "leader.files" },
      ["g"] = { keymap = "leader.git" },
      ["i"] = { keymap = "leader.pins" },
      ["k"] = { keymap = "leader.cursors" },
      ["l"] = { keymap = "leader.live" },
      ["m"] = ned.cmd.move.indentation,
      ["o"] = ned.cmd.settings.menu,
      ["p"] = { keymap = "leader.project" },
      ["r"] = { keymap = "leader.replace" },
      ["s"] = { keymap = "leader.search" },
      ["t"] = { keymap = "leader.terminals" },
      ["w"] = { keymap = "leader.windows" },
    },

    ["leader.agents"] = {
      ["/"] = ned.cmd.agents.resume,
      ["N"] = ned.cmd.agents.deny,
      ["SPC"] = ned.cmd.agents.next_waiting,
      ["Y"] = ned.cmd.agents.allow_always,
      ["b"] = ned.cmd.agents.switch,
      ["c"] = ned.cmd.agents.cancel,
      ["d"] = ned.cmd.agents.send_diagnostics,
      ["h"] = ned.cmd.agents.new_here,
      ["i"] = ned.cmd.agents.insert_reply,
      ["k"] = ned.cmd.agents.kill,
      ["l"] = ned.cmd.agents.list,
      ["n"] = ned.cmd.agents.new_project,
      ["q"] = ned.cmd.agents.ask,
      ["r"] = ned.cmd.agents.review,
      ["s"] = ned.cmd.agents.send,
      ["w"] = ned.cmd.agents.new_worktree,
      ["y"] = ned.cmd.agents.allow,
    },

    ["leader.buffers"] = {
      ["d"] = ned.cmd.compare.buffers,
      ["e"] = ned.cmd.lua.eval_buffer,
      ["k"] = ned.cmd.buffer.kill_current,
      ["m"] = ned.cmd.buffer.kill_matching,
      ["o"] = ned.cmd.buffer.kill_others,
      ["r"] = ned.cmd.buffer.rename,
      ["s"] = ned.cmd.buffer.scratch,
      ["v"] = ned.cmd.buffer.revert,
    },

    ["leader.compile"] = {
      ["h"] = ned.cmd.compile.here,
      ["p"] = ned.cmd.compile.project,
      ["r"] = ned.cmd.compile.recompile,
    },

    ["leader.cursors"] = {
      ["1"] = ned.cmd.cursors.insert_numbers,
      ["U"] = ned.cmd.cursors.unmark_previous,
      ["n"] = ned.cmd.cursors.skip_next,
      ["p"] = ned.cmd.cursors.skip_previous,
      ["r"] = ned.cmd.cursors.regexp_mark,
      ["u"] = ned.cmd.cursors.unmark_next,
    },

    ["leader.dirs"] = {
      ["j"] = ned.cmd.dir.jump_dwim,
      ["z"] = ned.cmd.dir.zoxide,
    },

    ["leader.edit"] = {
      ["S"] = ned.cmd.edit.surround_delete,
      ["a"] = ned.cmd.edit.align_regexp,
      ["c"] = ned.cmd.edit.surround_replace,
      ["d"] = ned.cmd.edit.duplicate,
      ["i"] = ned.cmd.case.inflection_cycle,
      ["j"] = ned.cmd.edit.join_next,
      ["n"] = ned.cmd.edit.move_lines_down,
      ["p"] = ned.cmd.edit.move_lines_up,
      ["s"] = ned.cmd.edit.surround_add,
      ["u"] = ned.cmd.undo.tree,
    },

    ["leader.files"] = {
      ["."] = ned.cmd.file.find_at_point,
      ["c"] = ned.cmd.compare.files,
      ["d"] = ned.cmd.path.copy_dir,
      ["h"] = ned.cmd.file.find_here,
      ["l"] = ned.cmd.file.locate,
      ["n"] = ned.cmd.path.copy_name,
      ["r"] = ned.cmd.file.recent,
      ["y"] = ned.cmd.path.copy_full,
    },

    ["leader.git"] = {
      ["/"] = ned.cmd.git.find_file,
      ["B"] = ned.cmd.git.branches_pick,
      ["L"] = ned.cmd.git.log_line,
      ["M"] = ned.cmd.git.file_dispatch,
      ["a"] = ned.cmd.git.hunk_show_all,
      ["b"] = ned.cmd.blame.line_toggle,
      ["f"] = ned.cmd.git.log_file,
      ["h"] = { cmd = ned.cmd.git.hunk_stage, repeats = false },
      ["i"] = ned.cmd.git.staging,
      ["l"] = ned.cmd.git.log,
      ["m"] = ned.cmd.git.dispatch,
      ["o"] = ned.cmd.git.switch_repo,
      ["s"] = ned.cmd.git.status_dwim,
      ["z"] = ned.cmd.git.stash_pick,
    },

    ["leader.live"] = {
      ["b"] = ned.cmd.live.back,
      ["o"] = ned.cmd.live.side_focus,
      ["p"] = ned.cmd.live.side,
      ["s"] = ned.cmd.live.switch,
    },

    ["leader.pins"] = {
      ["j"] = ned.cmd.pin.jump,
      ["k"] = ned.cmd.pin.delete,
      ["l"] = ned.cmd.pin.list,
      ["r"] = ned.cmd.pin.rename,
      ["s"] = ned.cmd.pin.set,
      ["t"] = ned.cmd.pin.store,
    },

    ["leader.project"] = {
      ["c"] = ned.cmd.compile.project,
      ["f"] = ned.cmd.file.find_project,
      ["p"] = ned.cmd.project.switch,
      ["s"] = ned.cmd.grep.project,
      ["t"] = ned.cmd.project.run_task,
    },

    ["leader.replace"] = {
      ["a"] = ned.cmd.replace.regexp,
      ["r"] = ned.cmd.replace.query,
      ["x"] = ned.cmd.replace.query_regexp,
    },

    ["leader.search"] = {
      ["h"] = ned.cmd.grep.here,
      ["i"] = ned.cmd.symbol.pick_project,
      ["j"] = ned.cmd.jump.char_timer,
      ["l"] = ned.cmd.jump.line,
      ["p"] = ned.cmd.grep.project,
      ["r"] = ned.cmd.search.in_region,
    },

    ["leader.terminals"] = {
      ["I"] = ned.cmd.terminal.insert_history,
      ["h"] = ned.cmd.terminal.new_here,
      ["i"] = ned.cmd.terminal.insert_screen,
      ["r"] = ned.cmd.terminal.send_region,
      ["s"] = ned.cmd.terminal.switch,
      ["t"] = ned.cmd.terminal.toggle,
    },

    ["leader.windows"] = {
      ["P"] = ned.cmd.popup.toggle_type,
      ["b"] = ned.cmd.window.balance,
      ["k"] = ned.cmd.window.kill_buffer_and_window,
      ["p"] = ned.cmd.popup.toggle,
      ["r"] = ned.cmd.window.rotate,
      ["s"] = ned.cmd.window.swap,
    },

    ["leader.terminals:terminal-input"] = {
      ["2"] = { cmd = ned.cmd.terminal.split, args = { "below" } },
      ["3"] = { cmd = ned.cmd.terminal.split, args = { "right" } },
      ["B"] = ned.cmd.terminal.history_to_buffer,
      ["Y"] = { cmd = ned.cmd.terminal.copy_output, args = { "command" } },
      ["b"] = ned.cmd.terminal.screen_to_buffer,
      ["e"] = ned.cmd.terminal.edit_input,
      ["n"] = ned.cmd.terminal.new_tab,
      ["y"] = ned.cmd.terminal.copy_output,
      ["z"] = ned.cmd.terminal.zoom,
    },

    ["leader:terminal-input"] = {
      ["["] = ned.cmd.terminal.copy_mode,
      ["ESC"] = ned.cmd.terminal.copy_mode,
      ["-"] = ned.cmd.terminal.cd_previous,
      ["t"] = { keymap = "leader.terminals:terminal-input" },
      ["C-q"] = ned.cmd.terminal.send_quoted,
      ["M-m"] = { cmd = ned.cmd.terminal.send, args = { "M-m" } },
      ["M-x"] = { cmd = ned.cmd.terminal.send, args = { "M-x" } },
      -- "prefixed" swaps which keys go to ned and which go to the program.
      ["M-o"] = { cmd = ned.cmd.terminal.reserved_chord, args = { "M-o", "prefixed" } },
      ["M-r"] = { cmd = ned.cmd.terminal.reserved_chord, args = { "M-r", "prefixed" } },
      ["M-s"] = { cmd = ned.cmd.terminal.reserved_chord, args = { "M-s", "prefixed" } },
      ["M-t"] = { cmd = ned.cmd.terminal.reserved_chord, args = { "M-t", "prefixed" } },
    },

    ------------------------------------------------------------
    -- Prompts, search and menus

    prompt = {
      ["<down>"] = ned.cmd.prompt.next_line_or_history,
      ["<next>"] = ned.cmd.prompt.history_next,
      ["<prior>"] = ned.cmd.prompt.history_previous,
      ["<up>"] = ned.cmd.prompt.previous_line_or_history,
      ["C-M-c"] = ned.cmd.prompt.submit,
      ["C-]"] = ned.cmd.prompt.abort,
      ["C-x <up>"] = ned.cmd.prompt.history_pick,
      ["M-<"] = ned.cmd.prompt.input_start,

      ["<remap> <file.find_here>"] = block_on("M-s d"),
      ["<remap> <file.locate>"] = block_on("M-s c"),
      ["<remap> <grep.here>"] = block_on("M-s g"),
      ["<remap> <grep.project>"] = block_on("M-s r"),
      ["<remap> <move.down>"] = ned.cmd.prompt.next_line_or_history,
      ["<remap> <move.up>"] = ned.cmd.prompt.previous_line_or_history,
      ["<remap> <search.lines>"] = block_on("M-s l", "M-s o"),
    },

    ["prompt:compile-command"] = {
      ["C-c C-d"] = ned.cmd.compile.prompt_dir,
      ["M-d"] = false,
    },

    ["prompt:background-command"] = {
      ["C-c C-d"] = ned.cmd.shell.prompt_dir,
      ["M-d"] = false,
    },

    picker = {
      ["<backtab>"] = ned.cmd.complete.at_point,
      ["<next>"] = ned.cmd.completion.page_next,
      ["<prior>"] = ned.cmd.completion.page_previous,
      ["C-j"] = ned.cmd.prompt.submit,
      ["M-<down>"] = ned.cmd.completion.next,
      ["M-<up>"] = ned.cmd.completion.previous,
      ["M-RET"] = ned.cmd.prompt.submit_input,
      ["TAB"] = { cmd = ned.cmd.complete.at_point, when = "picker.filtering" },
      ["<remap> <prompt.input_start>"] = false,
    },

    ["question:replace"] = {
      -- Other unanswered keys end the query and run again in the buffer.
      ["<f1>"] = ned.cmd.replace.help,
      ["<remap> <prompt.read_key>"] = block_on(
        "<next>", "<prior>", "C-M-S-v", "C-M-v", "C-r", "C-v", "C-w", "M-<next>", "M-<prior>", "M-v", "d"
      ),
    },

    search = {
      ["C-M-r"] = ned.cmd.isearch.repeat_backward,
      ["C-M-s"] = ned.cmd.isearch.repeat_forward,
      ["M-s M-<"] = ned.cmd.isearch.first,
      ["M-s M->"] = ned.cmd.isearch.last,
      ["S-SPC"] = { cmd = ned.cmd.isearch.printing_char, args = { " " } },
      ["TAB"] = { cmd = ned.cmd.isearch.printing_char, args = { "\t" } },

      ["<remap> <complete.at_point>"] = "undefined",
      -- Leave ESC to menu search. A global quit cannot restore the search origin.
      ["<remap> <keyboard.quit_dwim>"] = "undefined",
      ["<remap> <move.group_in>"] = block_on("C-M-d"),
    },

    menu = {
      ["C-t"] = ned.cmd.menu.quit,
    },

    ------------------------------------------------------------
    -- Pages and lists

    page = {
      ["-"] = ned.cmd.prefix.negative,
      ["0"] = ned.cmd.prefix.digit,
      ["1"] = ned.cmd.prefix.digit,
      ["2"] = ned.cmd.prefix.digit,
      ["3"] = ned.cmd.prefix.digit,
      ["4"] = ned.cmd.prefix.digit,
      ["5"] = ned.cmd.prefix.digit,
      ["6"] = ned.cmd.prefix.digit,
      ["7"] = ned.cmd.prefix.digit,
      ["8"] = ned.cmd.prefix.digit,
      ["9"] = ned.cmd.prefix.digit,
      ["DEL"] = ned.cmd.view.page_up,
      ["S-SPC"] = ned.cmd.view.page_up,
      ["SPC"] = ned.cmd.view.page_down,
    },

    ["help-page"] = {
      ["C-c C-c"] = ned.cmd.help.at_point,
      ["<remap> <complete.at_point>"] = "undefined",
      ["<remap> <edit.indent_for_tab>"] = "undefined",
    },

    ["manual-page"] = {
      ["<remap> <complete.at_point>"] = "undefined",
      ["<remap> <edit.indent_for_tab>"] = "undefined",
    },

    list = {
      ["-"] = browsing(ned.cmd.prefix.negative),
      ["RET"] = browsing(ned.cmd.list.visit),
      ["<remap> <edit.transpose_chars>"] = browsing "undefined",
    },

    ["buffer-list"] = {
      ["1"] = false,
      ["2"] = false,
      ["C-k"] = browsing(ned.cmd.buffer_list.mark_kill),
      ["C-o"] = browsing(ned.cmd.list.preview),
      ["M-<backspace>"] = browsing(ned.cmd.buffer_list.unmark_all),
      ["M-DEL"] = browsing(ned.cmd.buffer_list.unmark_all),
      ["SPC"] = browsing(ned.cmd.move.down),
      ["e"] = browsing(ned.cmd.list.visit),
      ["f"] = browsing(ned.cmd.list.visit),
      ["n"] = browsing(ned.cmd.move.down),
      ["o"] = browsing(ned.cmd.list.visit_other),
      ["p"] = browsing(ned.cmd.move.up),
      ["t"] = false,

      ["<remap> <complete.at_point>"] = browsing "undefined",
      ["<remap> <edit.delete_char>"] = browsing "undefined",
      ["<remap> <edit.indent_for_tab>"] = browsing "undefined",
    },

    ["compile-output"] = {
      ["C-o"] = browsing(ned.cmd.list.preview),
      ["M-n"] = browsing(ned.cmd.compile.next_message),
      ["M-p"] = browsing(ned.cmd.compile.previous_message),
      ["RET"] = browsing(ned.cmd.list.visit_other),
    },

    results = {
      [","] = { cmd = ned.cmd.list.previous, when = "results.items" },
      ["."] = { cmd = ned.cmd.list.next, when = "results.items" },
      ["C-c C-c"] = { cmd = ned.cmd.list.visit, when = "results.items" },
      ["N"] = { cmd = ned.cmd.list.next_file, when = "results.files" },
      ["P"] = { cmd = ned.cmd.list.previous_file, when = "results.files" },
      ["RET"] = { cmd = ned.cmd.list.visit, when = "results.items" },
      ["TAB"] = { cmd = false, when = "results.items" },
      ["<remap> <edit.indent_for_tab>"] = { cmd = "undefined", when = "results.items" },
    },

    dir = {
      ["* ?"] = browsing(ned.cmd.dir.unmark_all),
      ["."] = false,
      ["C-,"] = browsing(ned.cmd.dir.duplicate),
      ["C-o"] = browsing(ned.cmd.list.preview),
      ["C-x v v"] = browsing(ned.cmd.dir.git_next_action),
      ["DEL"] = false,
      ["M-<backspace>"] = browsing(ned.cmd.dir.unmark_all),
      ["M-DEL"] = browsing(ned.cmd.dir.unmark_all),
      ["S-SPC"] = browsing(ned.cmd.move.up),
      ["SPC"] = browsing(ned.cmd.move.down),
      ["W"] = false,
      ["X"] = browsing(ned.cmd.dir.shell_command),
      ["e"] = browsing(ned.cmd.list.visit),
      ["i"] = browsing(ned.cmd.dir.insert_subdir),
      ["l"] = browsing(ned.cmd.dir.find_files_again),
      ["y"] = false,

      ["<remap> <edit.delete_backward_char>"] = browsing "undefined",
      ["<remap> <move.group_backward>"] = browsing "undefined",
      ["<remap> <move.group_forward>"] = browsing "undefined",
      ["<remap> <move.group_in>"] = block_on("C-M-d"),
      ["<remap> <move.group_out>"] = block_on("C-M-u"),
      ["<remap> <undo.undo>"] = browsing "undefined",
    },

    archive = {
      ["DEL"] = false,
      ["E"] = browsing(ned.cmd.list.visit_other),
      ["M-<backspace>"] = browsing(ned.cmd.archive.unmark_all),
      ["M-DEL"] = browsing(ned.cmd.archive.unmark_all),
      ["SPC"] = browsing(ned.cmd.move.down),
      ["<remap> <edit.delete_backward_char>"] = browsing "undefined",
      ["<remap> <edit.delete_char>"] = browsing "undefined",
    },

    ------------------------------------------------------------
    -- Git, diffs and comparisons

    ["git-page"] = {
      ["C-c ^ RET"] = ned.cmd.git.conflict_keep_current,
      ["C-c ^ a"] = ned.cmd.git.conflict_keep_all,
      ["C-c ^ b"] = ned.cmd.git.conflict_keep_base,
      ["C-c ^ l"] = ned.cmd.git.conflict_keep_lower,
      ["C-c ^ m"] = ned.cmd.git.conflict_keep_upper,
      ["C-c ^ o"] = ned.cmd.git.conflict_keep_lower,
      ["C-c ^ u"] = ned.cmd.git.conflict_keep_upper,
    },

    ["git-diff"] = {
      ["C-c C-b"] = ned.cmd.diff.refine_hunk,
      ["C-c C-c"] = ned.cmd.git.visit,
      ["C-c C-r"] = ned.cmd.git.diff_flip_revs,
      ["M-N"] = ned.cmd.diff.next_file,
      ["M-P"] = ned.cmd.diff.previous_file,
      ["M-RET"] = ned.cmd.git.visit,
      ["M-o"] = ned.cmd.git.visit,
    },

    ["git-diff-edit"] = {
      ["C-c C-o"] = ned.cmd.diff.other_side,
      ["M-d"] = false,
    },

    ["file-in-git"] = {
      ["C-x v"] = false,
    },

    diff = {
      ["C-c C-b"] = ned.cmd.diff.refine_hunk,
      ["ESC <backtab>"] = ned.cmd.diff.hunk_previous,
      ["M-<backtab>"] = ned.cmd.diff.hunk_previous,
      ["M-TAB"] = ned.cmd.diff.hunk_next,
      ["M-n"] = ned.cmd.diff.hunk_next,
      ["M-p"] = ned.cmd.diff.hunk_previous,
    },

    ["merge-conflicts"] = {
      ["C-c ^ E"] = ned.cmd.conflict.merge_view,
      ["C-c ^ RET"] = ned.cmd.conflict.keep_current,
      ["C-c ^ b"] = ned.cmd.conflict.keep_base,
      ["C-c ^ l"] = ned.cmd.conflict.keep_theirs,
      ["C-c ^ m"] = ned.cmd.conflict.keep_ours,
      ["C-c ^ n"] = ned.cmd.conflict.next,
      ["C-c ^ o"] = ned.cmd.conflict.keep_theirs,
      ["C-c ^ p"] = ned.cmd.conflict.previous,
      ["C-c ^ u"] = ned.cmd.conflict.keep_ours,
    },

    comparison = {
      ["C-c = c"] = ned.cmd.compare.copy_hunk,
      ["C-c = l"] = ned.cmd.compare.layout_toggle,
      ["C-c = n"] = ned.cmd.compare.next_hunk,
      ["C-c = p"] = ned.cmd.compare.previous_hunk,
      ["C-c = q"] = ned.cmd.compare["end"],
      ["C-c = r"] = ned.cmd.compare.revert_hunk,
      ["C-c = s"] = ned.cmd.compare.swap,
    },

    ------------------------------------------------------------
    -- Files, pictures and bytes

    ["changed-on-disk"] = {
      ["C-c m"] = false,
    },

    image = {
      ["C-c C-x"] = ned.cmd.hex.mode,
      ["w"] = ned.cmd.path.copy_full,

      ["<remap> <edit.electric_newline>"] = "undefined",
      ["<remap> <move.buffer_end>"] = "undefined",
      ["<remap> <move.buffer_start>"] = "undefined",
      ["<remap> <move.down>"] = "undefined",
      ["<remap> <move.left>"] = "undefined",
      ["<remap> <move.line_end>"] = "undefined",
      ["<remap> <move.line_start>"] = "undefined",
      ["<remap> <move.right>"] = "undefined",
      ["<remap> <move.up>"] = "undefined",
      ["<remap> <view.page_down>"] = "undefined",
      ["<remap> <view.page_up>"] = "undefined",
      ["<remap> <view.scroll_left>"] = "undefined",
      ["<remap> <view.scroll_right>"] = "undefined",
    },

    hex = {
      ["M-j"] = ned.cmd.hex.goto_offset,
      ["<remap> <case.capitalize_word>"] = "undefined",
      ["<remap> <case.downcase_word>"] = "undefined",
      ["<remap> <case.upcase_word>"] = "undefined",
      ["<remap> <complete.at_point>"] = "undefined",
      ["<remap> <edit.delete_backward_char>"] = "undefined",
      ["<remap> <edit.delete_char>"] = "undefined",
      ["<remap> <edit.electric_newline>"] = "undefined",
      ["<remap> <edit.fill_paragraph>"] = "undefined",
      ["<remap> <edit.insert_next_key>"] = "undefined",
      ["<remap> <edit.kill_expression>"] = "undefined",
      ["<remap> <edit.kill_line>"] = "undefined",
      ["<remap> <edit.kill_region>"] = "undefined",
      ["<remap> <edit.kill_word>"] = "undefined",
      ["<remap> <edit.open_line>"] = "undefined",
      ["<remap> <edit.tab_to_tab_stop>"] = "undefined",
      ["<remap> <edit.transpose_chars>"] = "undefined",
      ["<remap> <edit.transpose_words>"] = "undefined",
      ["<remap> <edit.yank>"] = "undefined",
      ["<remap> <edit.yank_pop>"] = "undefined",
      ["<remap> <edit.zap_to_char>"] = "undefined",
      ["<remap> <hex.goto_offset>"] = block_on("M-g"),
      ["<remap> <move.definition_end>"] = block_on("C-M-e"),
      ["<remap> <move.definition_start>"] = block_on("C-M-a"),
      ["<remap> <move.expression_backward>"] = block_on("C-M-b"),
      ["<remap> <move.expression_forward>"] = block_on("C-M-f"),
      ["<remap> <move.group_in>"] = block_on("C-M-d"),
      ["<remap> <move.word_backward>"] = block_on("M-<left>", "M-b"),
      ["<remap> <move.word_forward>"] = block_on("M-<right>", "M-f"),
      ["<remap> <search.lines>"] = "undefined",
    },

    ------------------------------------------------------------
    -- Terminals

    ["terminal-input"] = {
      -- terminal.char_reserved decides which of these keys ned handles.
      ["M-o"] = { cmd = ned.cmd.terminal.reserved_chord, args = { "M-o" }, when = "terminal.program_keeps" },
      ["M-r"] = { cmd = ned.cmd.terminal.reserved_chord, args = { "M-r" }, when = "terminal.program_keeps" },
      ["M-s"] = { cmd = ned.cmd.terminal.reserved_chord, args = { "M-s" }, when = "terminal.program_keeps" },
      ["M-t"] = { cmd = ned.cmd.terminal.reserved_chord, args = { "M-t" }, when = "terminal.program_keeps" },
    },

    ["terminal-copy"] = {
      ["<"] = ned.cmd.move.buffer_start,
      [">"] = ned.cmd.move.buffer_end,
      ["?"] = edit_input,
      ["C-c C-n"] = ned.cmd.terminal.prompt_next,
      ["C-c C-p"] = ned.cmd.terminal.prompt_previous,
      ["C-c M-o"] = ned.cmd.terminal.select_output,
      ["DEL"] = ned.cmd.view.page_up,
      ["ESC"] = ned.cmd.terminal.copy_escape,
      ["s"] = edit_input,
      ["t"] = edit_input,
      ["<remap> <modal.normal_toggle>"] = "undefined",
    },

    -- terminal-copy can leave these keys to normal state, which has no insert keys in this scheme.
    ["normal:terminal-copy"] = {
      ["?"] = ned.cmd.terminal.char_mode,
      ["s"] = ned.cmd.terminal.char_mode,
      ["t"] = ned.cmd.terminal.char_mode,
    },
  },
}
