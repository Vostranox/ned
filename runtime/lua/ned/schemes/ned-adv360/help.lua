-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

local actions = {
  ["TAB"] = ned.cmd.help.next_link,
  ["<backtab>"] = ned.cmd.help.previous_link,
}
for _, rows in ipairs { ned.keymap.__page_actions, ned.keymap.__help_history } do
  for key, command in pairs(rows) do
    actions[key] = command
  end
end

return {
  -- The guide looks up history keys in this map even when opened from a file.
  ["help-page"] = {
    ["l"] = false,
    ["r"] = false,
  },

  ["help-page-in-normal"] = actions,
}
