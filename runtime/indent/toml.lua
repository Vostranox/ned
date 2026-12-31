-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
--
-- Ported from GNU Emacs's toml-ts-mode.el (`toml-ts-mode--indent-rules`): the indentation rules of TOML,
-- indented by `toml-ts-indent-offset` (2). Patterns are Rust regexes searched anywhere in the node type,
-- as Emacs searches them: `array` also matches `table_array_element`, so the keys of a `[[table]]` go
-- one step in while those of a `[table]` stay at column 0, as in Emacs.

return {
  { node_is = "\\]", anchor = "parent-bol", offset = 0 },
  { parent_is = "string", anchor = "parent-bol", offset = "offset" },
  { parent_is = "array", anchor = "parent-bol", offset = "offset" },
}
