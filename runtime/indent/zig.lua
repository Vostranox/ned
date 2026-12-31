-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
--
-- Ported from zig-ts-mode's `zig-ts--indent-rules`: the indentation rules of Zig. Patterns are Rust
-- regexes searched anywhere in the node type.

return {
  { parent_is = "source_file", anchor = "column-0", offset = 0 },
  { node_is = "\\)", anchor = "parent-bol", offset = 0 },
  { node_is = "\\]", anchor = "parent-bol", offset = 0 },
  { node_is = "\\}", anchor = "parent-bol", offset = 0 },
  { parent_is = "multiline_string", anchor = "prev-line", offset = 0 },
  { node_is = ";", anchor = "parent-bol", offset = 0 },
  { match = { node = "else", parent = "if" }, anchor = "parent-bol", offset = 0 },
  { parent_is = "if", anchor = "parent-bol", offset = "offset" },
  { parent_is = "else", anchor = "parent-bol", offset = "offset" },
  { parent_is = "while", anchor = "parent-bol", offset = "offset" },
  { parent_is = "for", anchor = "parent-bol", offset = "offset" },
  { parent_is = "switch", anchor = "parent-bol", offset = "offset" },
  { parent_is = "assignment_expression", anchor = "parent-bol", offset = 0 },
  { parent_is = "field_expression", anchor = "parent-bol", offset = "offset" },
  { parent_is = "variable_declaration", anchor = "parent-bol", offset = "offset" },
  { parent_is = "struct_declaration", anchor = "parent-bol", offset = "offset" },
  { parent_is = "enum_declaration", anchor = "parent-bol", offset = "offset" },
  { parent_is = "union_declaration", anchor = "parent-bol", offset = "offset" },
  { parent_is = "opaque_declaration", anchor = "parent-bol", offset = "offset" },
  { parent_is = "container_field", anchor = "parent-bol", offset = "offset" },
  { parent_is = "initializer_list", anchor = "parent-bol", offset = "offset" },
  { parent_is = "block", anchor = "parent-bol", offset = "offset" },
  { parent_is = "arguments", anchor = "parent-bol", offset = "offset" },
  { parent_is = "parameters", anchor = "parent-bol", offset = "offset" },
  { no_node = true, anchor = "parent-bol", offset = 0 },
}
