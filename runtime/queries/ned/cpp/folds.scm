; SPDX-License-Identifier: Apache-2.0
; Source: https://github.com/nvim-treesitter/nvim-treesitter, commit 1a4f47b03dfe92d28de7d5654c67327ef008c9e6, runtime/queries/cpp/folds.scm.
; Forked for ned. Original query follows the provenance header.
; inherits: c

[
  (for_range_loop)
  (class_specifier)
  (field_declaration
    type: (enum_specifier)
    default_value: (initializer_list))
  (template_declaration)
  (namespace_definition)
  (try_statement)
  (catch_clause)
  (lambda_expression)
] @fold
