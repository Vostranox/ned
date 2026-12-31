; SPDX-License-Identifier: Apache-2.0
; Source: https://github.com/nvim-treesitter/nvim-treesitter, commit 1a4f47b03dfe92d28de7d5654c67327ef008c9e6, runtime/queries/java/folds.scm.
; Forked for ned. Original query follows the provenance header.
[
  (block)
  (class_body)
  (constructor_declaration)
  (argument_list)
  (annotation_argument_list)
  (import_declaration)+
] @fold
