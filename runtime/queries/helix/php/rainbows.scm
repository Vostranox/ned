; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/php/rainbows.scm.
; Copied unmodified below this header.
[
  (declaration_list)
  (compound_statement)
  (array_creation_expression)
  (subscript_expression)
  (parenthesized_expression)
  (formal_parameters)
  (arguments)
  (catch_clause)
  (foreach_statement)
  (switch_block)
  (anonymous_function_use_clause)
] @rainbow.scope

["(" ")" "[" "]" "{" "}"] @rainbow.bracket
