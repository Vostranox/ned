-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026-2027 Vostranox

local terminal_input = {
  ["<f12>"] = ned.cmd.terminal.passthrough_toggle,
  -- A program can claim this key through terminal.program_keys.
  ["M-x"]   = { cmd = ned.cmd.command.execute, when = "terminal.program_keeps" },
  ["[t]"]   = ned.cmd.terminal.send_typed,
}
ned.keymap.set_many("terminal-input", terminal_input)

ned.keymap.set_many("terminal-passthrough", {
  ["<f12>"] = ned.cmd.terminal.passthrough_toggle,
  ["[t]"]   = ned.cmd.terminal.send_typed,
})

local terminal_copy = {
  -- At a line prompt, ESC keeps its normal state binding.
  ["ESC"]   = { cmd = ned.cmd.terminal.copy_escape, when = "terminal.no_line_prompt" },
  ["<f12>"] = ned.cmd.terminal.passthrough_toggle,
  ["RET"]   = ned.cmd.terminal.open_link_other,
  ["C-g"]   = ned.cmd.terminal.char_mode,
  ["C-r"]   = ned.cmd.terminal.search_backward,
  ["C-s"]   = ned.cmd.terminal.search_forward,
  ["g"]     = { cmd = ned.cmd.terminal.restart, when = "terminal.exited" },
  ["q"]     = { cmd = ned.cmd.terminal.quit, when = "terminal.quits" },

  ["<remap> <modal.insert>"] = {
    cmd = ned.cmd.terminal.edit_input, args = { "insert" }, when = "terminal.edits_line",
  },
  ["<remap> <modal.insert_replace>"] = {
    cmd = ned.cmd.terminal.edit_input, args = { "replace" }, when = "terminal.edits_line",
  },
}
ned.keymap.set_many("terminal-copy", terminal_copy)

-- TAB hands the line to the shell for completion.
ned.keymap.set("terminal-line-edit", "TAB", ned.cmd.terminal.line_to_shell)

ned.keymap.set_many("shell-output", {
  ["C-c C-s"] = ned.cmd.shell.send_input,
  ["q"]       = ned.cmd.window.quit_and_kill,
})

-- The leader needs its own layer if its first key already has a use here or in a scheme.
local scheme_input = {
  ["C-a"] = true, ["C-d"] = true, ["C-e"] = true, ["C-s"] = true, ["C-u"] = true, ["M-a"] = true,
  ["M-e"] = true, ["M-o"] = true, ["M-r"] = true, ["M-s"] = true, ["M-t"] = true,
}
local scheme_copy = {
  ["#"]   = true, ["$"] = true, [","] = true, ["."] = true, [";"] = true, ["<"] = true, [">"] = true,
  ["?"]   = true, ["<backspace>"] = true, ["C-l"] = true, ["C-t"] = true, ["C-u"] = true, ["M-a"] = true,
  ["M-e"] = true, ["l"] = true, ["s"] = true, ["t"] = true, ["u"] = true,
  ["C-c"] = true, ["DEL"] = true,
}
local input_override, copy_override = "terminal-input-override", "terminal-copy-override"
ned.keymap.layer { name = input_override, map = input_override, state = "char", priority = 951 }
ned.keymap.layer { name = copy_override, map = copy_override, state = "copy", priority = 811 }

-- A program can claim even the first chord of a prefix. Check before the leader override.
local program = "terminal-program"
ned.keymap.define(program, { doc = "Keys passed to the foreground program in char state." })
ned.keymap.set(program, "[t]", { cmd = ned.cmd.terminal.send_typed, when = "terminal.program_takes" })
ned.keymap.layer { name = program, map = program, state = "char", priority = 952 }

-- Suffixes belong to the named group, even when the scheme supplies its first command.
function ned.keymap.__terminal_leader(shared, replaced)
  local group = "leader:terminal-input"
  local function current()
    local first, leader = ned.keymap.__first_chord(ned.option.get("keys.leader_alt") or "M-m")
    local input = (terminal_input[first] or scheme_input[first]) and input_override or "terminal-input"
    local copy = (terminal_copy[first] or scheme_copy[first]) and copy_override or "terminal-copy"
    return leader, input, copy
  end
  local leader, input_map = current()
  if not replaced[input_map] then shared[input_map .. " " .. leader] = { keymap = group } end
  return function(maps)
    local keys, input_map, copy_map = current()
    local function free(map, path)
      if replaced[map] then return false end
      local rows = maps[map] or {}
      for at in (path .. " "):gmatch("() ") do
        if rows[path:sub(1, at - 1)] ~= nil then return false end
      end
      return true
    end
    local input, copy
    if free(copy_map, keys .. " x") then
      local rows = { [copy_map] = { [keys .. " x"] = ned.cmd.modal.normal_toggle } }
      copy = ned.keymap.set_maps(rows, nil, { source = "keys.leader_alt" })
    end
    if free(input_map, keys) then input = ned.keymap.__terminal_prefix(input_map, keys, group) end
    return { remove = function()
      if input then input:remove() end
      if copy then copy:remove() end
    end }
  end
end
