; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/python/rainbows.scm.
; Copied unmodified below this header.
[
  (future_import_statement)
  (import_from_statement)
  (with_clause)
  (parameters)
  (parenthesized_list_splat)
  (argument_list)
  (tuple_pattern)
  (list_pattern)
  (subscript)
  (list)
  (set)
  (tuple)
  (dictionary)
  (dictionary_comprehension)
  (set_comprehension)
  (list_comprehension)
  (generator_expression)
  (parenthesized_expression)
  (interpolation)
  (format_expression)
] @rainbow.scope

[
  "(" ")"
  "{" "}"
  "[" "]"
] @rainbow.bracket

; (string ["{{" "}}"] @rainbow.bracket) @rainbow.scope
