-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
--
-- Ported from GNU Emacs's json-ts-mode.el (`json-ts--indent-rules`): the indentation rules of JSON.
-- Object members and array elements go one step in from the opening line, and the closing bracket aligns
-- with that line.

return {
  { node_is = "^\\}$", anchor = "parent-bol", offset = 0 },
  { node_is = "^\\)$", anchor = "parent-bol", offset = 0 },
  { node_is = "^\\]$", anchor = "parent-bol", offset = 0 },
  { parent_is = "^object$", anchor = "parent-bol", offset = "offset" },
  { parent_is = "^array$", anchor = "parent-bol", offset = "offset" },
  { parent_is = "^document$", anchor = "column-0", offset = 0 },
}
