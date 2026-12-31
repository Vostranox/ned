-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

return {
  ["agent-composer"] = {
    -- Otherwise Shift falls through to the composer's history key.
    ["M-N"] = ned.cmd.compile.project,
  },

  ["live-panel"] = {
    ["M-RET"] = ned.cmd.live.fold_group,
    ["M-]"] = ned.cmd.window.side_next,
    ["a"] = ned.cmd.move.down,
    ["e"] = ned.cmd.move.up,
    ["<down>"] = ned.cmd.move.down,
    ["<up>"] = ned.cmd.move.up,
    [","] = ned.cmd.live.next_group,
    ["."] = ned.cmd.live.previous_group,
    ["/"] = ned.cmd.live.filter,
    ["RET"] = ned.cmd.list.visit_other,
    ["<backspace>"] = ned.cmd.list.preview,
    ["1"] = { cmd = ned.cmd.live.select_index, args = { 1 } },
    ["2"] = { cmd = ned.cmd.live.select_index, args = { 2 } },
    ["3"] = { cmd = ned.cmd.live.select_index, args = { 3 } },
    ["4"] = { cmd = ned.cmd.live.select_index, args = { 4 } },
    ["5"] = { cmd = ned.cmd.live.select_index, args = { 5 } },
    ["6"] = { cmd = ned.cmd.live.select_index, args = { 6 } },
    ["7"] = { cmd = ned.cmd.live.select_index, args = { 7 } },
    ["8"] = { cmd = ned.cmd.live.select_index, args = { 8 } },
    ["9"] = { cmd = ned.cmd.live.select_index, args = { 9 } },
    ["<remap> <keyboard.quit_dwim>"] = ned.cmd.live.back,
  },
}
