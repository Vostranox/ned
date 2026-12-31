; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/perl/rainbows.scm.
; Forked for ned. Original query follows the provenance header.
[
  (array_element_expression)
  (assignment_expression)
  (block)
  (function_call_expression)
  (hash_element_expression)
  (variable_declaration)
] @rainbow.scope

[
  "(" ")"
  "{" "}"
  "[" "]"
] @rainbow.bracket
