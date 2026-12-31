; SPDX-License-Identifier: Apache-2.0
; Source: https://github.com/nvim-treesitter/nvim-treesitter, commit 1a4f47b03dfe92d28de7d5654c67327ef008c9e6, runtime/queries/wgsl/folds.scm.
; Forked for ned. Original query follows the provenance header.
[
  (struct_declaration)
  (function_declaration)
  (if_statement)
  (switch_statement)
  (switch_body)
  (loop_statement)
  (for_statement)
  (while_statement)
] @fold
