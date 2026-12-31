-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- In a menu, run menu.help and press a key to find its entry ID.
-- Menus show entries up to their detail level (default 4).

-- Detail 5 also shows --set-upstream and --push-option.
ned.menus.edit("git.push", {
  ["git.push_elsewhere"] = { text = "another remote branch" },
  ["git.push_matching"] = { key = "M" },
  ["git.remote"] = { key = "R", text = "remotes...", menu = "git.remote", group = "Configure" },
  ["git.push_other"] = false,
}, { detail = 5 })

-- Hide gamma at the default detail level.
ned.menus.edit("settings.display", { ["font.gamma"] = { detail = 6 } })
