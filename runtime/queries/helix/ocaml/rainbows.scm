; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/ocaml/rainbows.scm.
[
  (list_expression)
  (parenthesized_expression)
  (parenthesized_pattern)
  (record_declaration)
  (record_expression)
] @rainbow.scope

[
  "(" ")"
  "{" "}"
  "[" "]"
] @rainbow.bracket
