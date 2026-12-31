; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/ruby/rainbows.scm.
; Forked for ned. Original query follows the provenance header.
[
  (begin_block)
  (end_block)
  (singleton_method)
  (block_parameters)
  (parenthesized_statements)
  (element_reference)
  (argument_list "(" ")")
  (block)
  (destructured_left_assignment)
  (interpolation)
  (string_array)
  (symbol_array)
  (regex)
  (array)
  (hash)
  (method_parameters)
] @rainbow.scope

[
  "#{"
  "{" "}"
  "(" ")"
  "%w(" "%i("
  "[" "]"
  "|"
  "/"
] @rainbow.bracket
