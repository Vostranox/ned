-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

return {
  -- The popup takes C-a and C-e before the prompt does.
  ["completion-popup"] = {
    ["C-a"] = ned.cmd.completion.next,
    ["C-e"] = ned.cmd.completion.previous,
  },

  ["completion-inline"] = {
    ["C-a"] = ned.cmd.completion.inline_next,
    ["C-e"] = ned.cmd.completion.inline_previous,
  },
}
