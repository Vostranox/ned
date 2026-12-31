-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
--
-- Ported from GNU Emacs's go-ts-mode.el (`go-ts-mode--indent-rules`): the indentation rules of Go,
-- indented with tabs. Patterns are Rust regexes searched anywhere in the node type.

return {
  { parent_is = "source_file", anchor = "column-0", offset = 0 },
  { node_is = "\\)", anchor = "parent-bol", offset = 0 },
  { node_is = "\\]", anchor = "parent-bol", offset = 0 },
  { node_is = "\\}", anchor = "parent-bol", offset = 0 },
  { node_is = "labeled_statement", anchor = "no-indent", offset = 0 },
  { parent_is = "raw_string_literal", anchor = "no-indent", offset = 0 },
  { parent_is = "argument_list", anchor = "parent-bol", offset = "offset" },
  { parent_is = "block", anchor = "parent-bol", offset = "offset" },
  -- tree-sitter-go wraps the statements of a block in a statement_list, which the
  -- mode's rules predate. The second and later statements align with the first.
  { parent_is = "^statement_list$", anchor = "parent-bol", offset = 0 },
  { parent_is = "communication_case", anchor = "parent-bol", offset = "offset" },
  { parent_is = "const_declaration", anchor = "parent-bol", offset = "offset" },
  { parent_is = "default_case", anchor = "parent-bol", offset = "offset" },
  { parent_is = "expression_case", anchor = "parent-bol", offset = "offset" },
  { parent_is = "selector_expression", anchor = "parent-bol", offset = "offset" },
  { parent_is = "expression_switch_statement", anchor = "parent-bol", offset = 0 },
  { parent_is = "field_declaration_list", anchor = "parent-bol", offset = "offset" },
  { parent_is = "import_spec_list", anchor = "parent-bol", offset = "offset" },
  { parent_is = "interface_type", anchor = "parent-bol", offset = "offset" },
  { parent_is = "labeled_statement", anchor = "parent-bol", offset = "offset" },
  { parent_is = "literal_value", anchor = "parent-bol", offset = "offset" },
  { parent_is = "parameter_list", anchor = "parent-bol", offset = "offset" },
  { parent_is = "select_statement", anchor = "parent-bol", offset = 0 },
  { parent_is = "type_case", anchor = "parent-bol", offset = "offset" },
  { parent_is = "type_declaration", anchor = "parent-bol", offset = "offset" },
  { parent_is = "type_spec", anchor = "parent-bol", offset = "offset" },
  { parent_is = "type_switch_statement", anchor = "parent-bol", offset = 0 },
  { parent_is = "var_declaration", anchor = "parent-bol", offset = "offset" },
  { parent_is = "var_spec_list", anchor = "parent-bol", offset = "offset" },
  { no_node = true, anchor = "parent-bol", offset = 0 },
}
