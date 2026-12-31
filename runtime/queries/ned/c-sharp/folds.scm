; SPDX-License-Identifier: Apache-2.0
; Source: https://github.com/nvim-treesitter/nvim-treesitter, commit 1a4f47b03dfe92d28de7d5654c67327ef008c9e6, runtime/queries/c_sharp/folds.scm.
; Forked for ned. Original query follows the provenance header.
body: [
  (declaration_list)
  (switch_body)
  (enum_member_declaration_list)
] @fold

accessors: (accessor_list) @fold

initializer: (initializer_expression) @fold

[
  (block)
  (preproc_if)
  (preproc_elif)
  (preproc_else)
  (using_directive)+
] @fold
