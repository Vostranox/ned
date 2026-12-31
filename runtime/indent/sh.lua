-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
--
-- Shell indentation (bash). Indent commands in blocks, functions, loops, branches
-- and case arms one step. Align closing words with the opener. Keep a case arm's `;;`
-- with its commands and leave here-documents as written.

return {
  opener = [[(?:^|[\s;])(?:then|do|else|in)\s*(?:#.*)?$]],
  rules = {
    { node_is = "^heredoc_(body|end)$", anchor = "no-indent", offset = 0 },
    { parent_is = "^heredoc_body$", anchor = "no-indent", offset = 0 },
    { parent_is = "^program$", anchor = "column-0", offset = 0 },
    { node_is = "^(\\}|\\)|fi|done|esac|elif_clause|else_clause|then|do|in)$", anchor = "parent-bol", offset = 0 },
    -- An arm whose pattern starts at column 0 with an escape (`\#*)`): tree-sitter-bash's word then takes
    -- in the newline before it, so the arm starts on the `case` line and its parent-bol is the `case`'s.
    -- Its first command goes one step in from the pattern's line, the rest (and `;;`) under the command
    -- before them, as in an indented arm.
    { query = [[(case_item . (word) @_w (#match? @_w "^\r?\n") . (_) @n)]], anchor = "prev-line", offset = "offset" },
    { query = [[(case_item . (word) @_w (#match? @_w "^\r?\n") _ @n)]], anchor = "prev-sibling", offset = 0 },
    { node_is = "^;;$", anchor = "parent-bol", offset = "offset" },
    { parent_is = "^(case_item|case_statement)$", anchor = "parent-bol", offset = "offset" },
    -- That pattern's own line: no node starts at its first non-blank, so the word is PARENT; it goes one
    -- step in from its `case`, as an indented pattern does.
    { n_p_gp = { node = "^$", parent = "^word$", grand_parent = "^case_item$" },
      anchor = "great-grand-parent", offset = "offset" },
    { parent_is = "^(compound_statement|do_group|if_statement|elif_clause|else_clause|subshell|while_statement|for_statement|c_style_for_statement)$",
      anchor = "parent-bol", offset = "offset" },
  },
}
