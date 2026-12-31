; SPDX-License-Identifier: Apache-2.0
; Source: https://github.com/nvim-treesitter/nvim-treesitter, commit 1a4f47b03dfe92d28de7d5654c67327ef008c9e6, runtime/queries/kotlin/folds.scm.
; Forked for ned. Original query follows the provenance header.
[
  (import_list)
  (when_expression)
  (control_structure_body)
  (lambda_literal)
  (function_body)
  (primary_constructor)
  (secondary_constructor)
  (anonymous_initializer)
  (class_body)
  (enum_class_body)
  (interpolated_expression)
] @fold
