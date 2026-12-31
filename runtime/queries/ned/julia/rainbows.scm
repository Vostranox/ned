; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/julia/rainbows.scm.
; Forked for ned. Original query follows the provenance header.
[
  (argument_list)
  (curly_expression)
  (parenthesized_expression)
  (tuple_expression)
  (vector_expression)
] @rainbow.scope

[
  "(" ")"
  "{" "}"
  "[" "]"
] @rainbow.bracket
