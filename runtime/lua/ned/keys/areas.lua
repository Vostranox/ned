-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The shared key files. core always loads; a scheme's `areas` chooses among the others.
-- Each place has one key file, apart from a few prompt and menu bindings in core.
-- Global and leader keys live in the schemes, apart from ned's own in core, global and help.
--
-- Some places are not where you may look first:
--   the Live panel                             agents
--   its picker, pins, tasks, all questions     prompt
--   the search that lists its matches          search
--   buffers, builds, search results            lists
--   the undo tree, trusting a project          pages
--   archives, the project tree                 dir
--   pictures, PDFs, bytes                      viewers
--   finishing a commit message                 editing-helpers
--   several cursors, snippets, counts          editing-helpers
--
-- The folder of a scheme uses the same names, with everything after the leader in init.lua.

-- A row is [keys] = binding: a command, a function, "undefined" or a table such as
-- { cmd = command, args = {…}, when = "condition" }. args and when are optional.
-- ned.keymap.ref(name) opens a group of keys here, { keymap = name } does in a scheme. false hides an inherited key.
-- In init.lua, call ned.keymap.set(place, keys, binding).

return {
  "core",
  "global",
  "actions",
  "agents",
  "compare",
  "completion",
  "dir",
  "editing-helpers",
  "git",
  "help",
  "language-servers",
  "lists",
  "menu",
  "pages",
  "prompt",
  "search",
  "terminal",
  "viewers",
  "settings",
}
