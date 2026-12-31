; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/nix/rainbows.scm.
; Forked for ned. Original query follows the provenance header.
[
  (formals)
  (parenthesized_expression)
  (attrset_expression)
  (let_attrset_expression)
  (rec_attrset_expression)
  (inherit_from)
  (interpolation)
  (list_expression)
] @rainbow.scope

[
  "${"
  "{" "}"
  "(" ")"
  "[" "]"
] @rainbow.bracket
