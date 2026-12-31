-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Use the item ID to rebind a key in init.lua.
-- ned.menus.edit("git.push", { ["git.push_other"] = { key = "O" } })
-- The ID defaults to the command, argument or submenu name.

-- A group without a title adds a column under the previous heading.
-- Items above detail 4 are hidden by default.
-- A false `when` hides an item. A true `inapt` disables it.

local menus = {}
local parts = {
  "dispatch", "branch", "remote", "stash", "submodule", "run", "other",
  "patch", "notes", "subtree", "ignore", "clone", "extras",
  "rebase", "merge", "sequencer", "tag", "worktree",
  "repository",
}
for _, part in ipairs(parts) do
  for name, menu in pairs(require("ned.git.menus." .. part)) do
    menu.source = "git/menus/" .. part .. ".lua"
    menus[name] = menu
  end
end
return menus
