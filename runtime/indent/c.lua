-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
--
-- Ported from GNU Emacs's c-ts-mode.el: the indentation rules of the C family (C, C++, GLSL) in its
-- style `bsd`, braces aligned with the statement that opens them. Patterns are Rust regexes searched
-- anywhere in the node type, as Emacs searches them. Emacs's two rules for Emacs's own C sources (DEFUN,
-- FOR_EACH_TAIL) are left out.
--
-- Preprocessor directives are transparent. Code indents as it would without the directives' lines,
-- as in cc-mode's c-mode. The rules use a parse of the text without those lines. Each directive
-- starts at column 0, even where the grammar reads it as an error.
--
-- The table omits c-ts-mode's rules for code under a directive (its first statement from the construct,
-- the next ones from the line before, a line after `#endif` from the last statement before it).
-- It keeps c-ts-mode's rules that name directives for backslash continuations.

return {
  virtual_brace = true,
  transparent_preproc = true,
  rules = {
    { fn = "c.directive", anchor = "column-0", offset = 0 },
    -- bsd: a block inside a block is a level deeper; a block that a statement opens aligns with it.
    { match = { node = "compound_statement", parent = "compound_statement" },
      anchor = "standalone-parent", offset = "offset" },
    { node_is = "compound_statement", anchor = "standalone-parent", offset = 0 },
    { parent_is = "translation_unit", anchor = "column-0", offset = 0 },
    { node_is = "else|case", anchor = "standalone-parent", offset = 0 },
    { match = { node = "while", parent = "do_statement" }, anchor = "parent", offset = 0 },
    "c.parenthesized_expression",
    "c.for_loop",
    "c.labels",
    -- Preprocessor directives, also those the grammar reads as an error (tree-sitter-glsl: `#undef`,
    -- `#pragma` with arguments), and a new line after such an error at top level: its directives
    -- start at column 0, as Emacs's C grammar read them.
    { node_is = "preproc", anchor = "column-0", offset = 0 },
    { node_is = "#endif", anchor = "column-0", offset = 0 },
    { fn = "c.error_directive", anchor = "column-0", offset = 0 },
    { ["and"] = { { no_node = true }, { n_p_gp = { parent = "^ERROR$", grand_parent = "^translation_unit$" } },
                  { fn = "c.after_directive_line" } },
      anchor = "column-0", offset = 0 },
    -- The lines of a directive that goes on past its first (a continued `#define` or `#include`).
    { n_p_gp = { parent = "preproc", grand_parent = "translation_unit" }, anchor = "column-0", offset = 0 },
    { ["and"] = { { no_node = true }, { parent_is = "\n|preproc" } },
      anchor = "c.standalone_parent", offset = "c.preproc_offset" },
    { parent_is = "preproc", anchor = "c.prev_sibling", offset = 0 },
    "c.macro_heuristic",
    { parent_is = "enum_specifier|function_de(?:clarator|finition)|struct_specifier|template_declaration|union_specifier",
      anchor = "standalone-parent", offset = 0 },
    { match = { node = "function_declarator", field = "declarator" }, anchor = "parent-bol", offset = 0 },
    -- Block comments: stars align after `/*`, text with the previous line's.
    { ["and"] = { { parent_is = "comment" }, { fn = "c_common.looking_at_star" } },
      anchor = "c_common.comment_start_after_first_star", offset = -1 },
    { fn = "c_common.comment_2nd_line", anchor = "c_common.comment_2nd_line", offset = 1 },
    { parent_is = "comment", anchor = "prev-adaptive-prefix", offset = 0 },
    { node_is = "access_specifier", anchor = "parent-bol", offset = 0 },
    { prev_line_is = "access_specifier", anchor = "parent-bol", offset = "offset" },
    -- Namespace and class bodies align with their braces instead of climbing a step per level.
    -- Members of a class go one step in from the line of its brace, also after a blank line
    -- (where Emacs aligns them with the first member, often `public:`). Members of a namespace stay
    -- at its column, as do the declarations of an `extern "C"` block.
    { match = { node = "^(?:declaration_list|field_declaration_list)$" }, anchor = "standalone-parent", offset = 0 },
    { ["and"] = { { parent_is = "^field_declaration_list$" }, { ["not"] = { node_is = "^}$" } } },
      anchor = "parent-bol", offset = "offset" },
    { n_p_gp = { parent = "^declaration_list$",
                 grand_parent = "^(?:linkage_specification|namespace_definition)$" },
      anchor = "standalone-parent", offset = 0 },
    "c_common.baseline",
  },
}
