-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
--
-- Ported from GNU Emacs's lua-ts-mode.el (`lua-ts--simple-indent-rules`): the indentation rules of Lua,
-- indented by `lua-ts-indent-offset` (4), continuation lines one step in
-- (`lua-ts-indent-continuation-lines`). Patterns are Rust regexes searched anywhere in the node type, as
-- Emacs searches them. Left out are the rules that need lua-ts-mode's own matcher functions: several
-- `end`s on one line, a table that is the last of several arguments of a call, and the anchor of a
-- multi-line `local` declaration's continuation (its lines go one step in from the statement here).

return {
  opener = [[(?:\b(?:then|do|else|repeat)|\bfunction\b[^()]*\([^()]*\))\s*(?:--.*)?$]],
  rules = {
    -- Multi-line strings and comments keep their lines as written.
    { ["or"] = { { ["and"] = { { node_is = "comment" }, { parent_is = "chunk" } } },
                 { parent_is = "comment_content" },
                 { parent_is = "string_content" },
                 { node_is = "\\]\\]" },
                 { node_is = "comment_end" } },
      anchor = "no-indent", offset = 0 },
    { n_p_gp = { node = "expression_list", parent = "assignment_statement", grand_parent = "variable_declaration" },
      anchor = "standalone-parent", offset = "offset" },
    { parent_is = "binary_expression", anchor = "standalone-parent", offset = "offset" },
    -- Function expressions in parentheses or argument lists, including immediately invoked ones.
    { ["or"] = { { n_p_gp = { node = "block", parent = "function_definition", grand_parent = "parenthesized_expression" } },
                 { n_p_gp = { node = "block", parent = "function_definition", grand_parent = "arguments" } } },
      anchor = "parent", offset = "offset" },
    { ["or"] = { { n_p_gp = { node = "end", parent = "function_definition", grand_parent = "parenthesized_expression" } },
                 { n_p_gp = { node = "end", parent = "function_definition", grand_parent = "arguments" } } },
      anchor = "parent", offset = 0 },
    -- Basic indentation.
    { ["or"] = { { node_is = "do" }, { node_is = "then" }, { node_is = "elseif_statement" },
                 { node_is = "else_statement" }, { node_is = "until" }, { node_is = "end" },
                 { node_is = "\\)" } },
      anchor = "standalone-parent", offset = 0 },
    { ["or"] = { { parent_is = "function_declaration" }, { parent_is = "function_definition" },
                 { parent_is = "do_statement" }, { parent_is = "for_statement" },
                 { parent_is = "repeat_statement" }, { parent_is = "while_statement" },
                 { parent_is = "if_statement" }, { parent_is = "else_statement" },
                 { parent_is = "elseif_statement" },
                 { match = { parent = "arguments", min = 1, max = 1 } },
                 { match = { parent = "parameters", min = 1, max = 1 } },
                 { match = { node = "field", parent = "table_constructor", min = 1, max = 1 } } },
      anchor = "standalone-parent", offset = "offset" },
    { parent_is = "block", anchor = "parent", offset = 0 },
    { parent_is = "chunk", anchor = "column-0", offset = 0 },
    { parent_is = "ERROR", anchor = "no-indent", offset = 0 },
    "c_common.baseline",
  },
}
