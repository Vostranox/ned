-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
--
-- Ported from GNU Emacs's cmake-ts-mode.el (`cmake-ts-mode--indent-rules`): the indentation rules of
-- CMake, indented by `cmake-ts-indent-offset` (2). Patterns are Rust regexes searched anywhere in the
-- node type, as Emacs searches them. The two rules Emacs adds only for the grammar releases that wrap
-- arguments in `argument_list` (v0.4.0) and bodies in `body` (v0.3.0) are both kept: the pinned grammar
-- has both nodes.

return {
  opener = [[(?i)^\s*(?:function|macro|foreach|while|if|elseif|else|block)\s*\(.*\)\s*(?:#.*)?$]],
  rules = {
    { node_is = "\\)", anchor = "parent-bol", offset = 0 },
    { node_is = "else_command", anchor = "parent-bol", offset = 0 },
    { node_is = "elseif_command", anchor = "parent-bol", offset = 0 },
    { node_is = "endforeach_command", anchor = "parent-bol", offset = 0 },
    { node_is = "endfunction_command", anchor = "parent-bol", offset = 0 },
    { node_is = "endif_command", anchor = "parent-bol", offset = 0 },
    { parent_is = "foreach_loop", anchor = "parent-bol", offset = "offset" },
    { parent_is = "function_def", anchor = "parent-bol", offset = "offset" },
    { parent_is = "if_condition", anchor = "parent-bol", offset = "offset" },
    { parent_is = "normal_command", anchor = "parent-bol", offset = "offset" },
    { parent_is = "argument_list", anchor = "grand-parent", offset = "offset" },
    { parent_is = "body", anchor = "grand-parent", offset = "offset" },
  },
}
