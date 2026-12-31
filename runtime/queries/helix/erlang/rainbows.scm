; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/erlang/rainbows.scm.
[
  (arguments "(" ")")
  (parenthesized_expression)
  (function_type)
  (record)
  (map)
  (map_update)
  (tuple)
  (bitstring)
  (list)
] @rainbow.scope

[
  "#"
  "{" "}"
  "(" ")"
  "[" "]"
  "<<" ">>"
] @rainbow.bracket
