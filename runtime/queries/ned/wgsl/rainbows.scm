; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/wgsl/rainbows.scm.
; Forked for ned. Original query follows the provenance header.
[
  (struct_declaration)
  (function_declaration)
  (attribute)
  (type_declaration)
  (compound_statement)
  (argument_list_expression)
  (postfix_expression)
  (variable_qualifier)
  (subscript_expression)
  (parenthesized_expression)
] @rainbow.scope

["(" ")" "[" "]" "{" "}" "<" ">"] @rainbow.bracket
