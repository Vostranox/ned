-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

return {
  ["diagnostic-list"] = {
    ["<backspace>"] = ned.cmd.list.preview,
    ["."] = ned.cmd.list.previous,
    [","] = ned.cmd.list.next,
  },
}
