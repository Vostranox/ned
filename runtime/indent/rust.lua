-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
--
-- Ported from GNU Emacs's rust-ts-mode.el (`rust-ts-mode--indent-rules`): the indentation rules of Rust.
-- Patterns are Rust regexes searched anywhere in the node type, so `block` also matches `match_block`,
-- which indents `match` arms. Lines no rule covers keep their indentation.

return {
  { parent_is = "source_file", anchor = "column-0", offset = 0 },
  { node_is = "\\)", anchor = "parent-bol", offset = 0 },
  { node_is = "\\]", anchor = "parent-bol", offset = 0 },
  { node_is = "\\}", anchor = { ["and"] = { "parent", "parent-bol" } }, offset = 0 },
  { ["and"] = { { parent_is = "comment" }, { fn = "c_common.looking_at_star" } },
    anchor = "c_common.comment_start_after_first_star", offset = -1 },
  { parent_is = "comment", anchor = "prev-adaptive-prefix", offset = 0 },
  { parent_is = "arguments", anchor = "parent-bol", offset = "offset" },
  { parent_is = "await_expression", anchor = "parent-bol", offset = "offset" },
  { parent_is = "array_expression", anchor = "parent-bol", offset = "offset" },
  { parent_is = "binary_expression", anchor = "parent-bol", offset = "offset" },
  { parent_is = "block", anchor = "parent-bol", offset = "offset" },
  { parent_is = "declaration_list", anchor = "parent-bol", offset = "offset" },
  { parent_is = "enum_variant_list", anchor = "parent-bol", offset = "offset" },
  { parent_is = "field_declaration_list", anchor = "parent-bol", offset = "offset" },
  { parent_is = "field_expression", anchor = "parent-bol", offset = "offset" },
  { parent_is = "field_initializer_list", anchor = "parent-bol", offset = "offset" },
  { parent_is = "let_declaration", anchor = "parent-bol", offset = "offset" },
  { parent_is = "macro_definition", anchor = "parent-bol", offset = "offset" },
  { parent_is = "parameters", anchor = "parent-bol", offset = "offset" },
  { parent_is = "struct_pattern", anchor = "parent-bol", offset = "offset" },
  { parent_is = "token_tree", anchor = "parent-bol", offset = "offset" },
  { parent_is = "use_list", anchor = "parent-bol", offset = "offset" },
}
