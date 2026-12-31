; SPDX-License-Identifier: Apache-2.0
; Source: https://github.com/nvim-treesitter/nvim-treesitter, commit 1a4f47b03dfe92d28de7d5654c67327ef008c9e6, runtime/queries/swift/folds.scm.
; Forked for ned. Original query follows the provenance header.
; format-ignore
[
  (protocol_body)
  (class_body)
  (enum_class_body)
  (function_body)
  (computed_property)

  (computed_getter)
  (computed_setter)

  (do_statement)
  (if_statement)
  (for_statement)
  (switch_statement)
  (while_statement)
  (guard_statement)
  (switch_entry)

  (type_parameters)
  (tuple_type)
  (array_type)
  (dictionary_type)

  (call_expression)
  (tuple_expression)
  (array_literal)
  (dictionary_literal)
  (lambda_literal)
  (willset_didset_block)
  (willset_clause)
  (didset_clause)

  (import_declaration)+
] @fold
