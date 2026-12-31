; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/elixir/rainbows.scm.
; Forked for ned. Original query follows the provenance header.
[
  (block)
  (interpolation)
  (list)
  (tuple)
  (bitstring)
  (map)
  (unary_operator
    operator: "&")
  (arguments "(" ")")
  (access_call)
  (sigil)
] @rainbow.scope

[
  "(" ")"
  "%"
  "{" "}"
  "[" "]"
  "<<" ">>"
  "#{"
  "|"
] @rainbow.bracket
