; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/clojure/rainbows.scm.
; Forked for ned. Original query follows the provenance header.
[
  (list_lit)
  (map_lit)
  (vec_lit)
  (anon_fn_lit)
] @rainbow.scope

[
  "(" ")"
  "#"
  "{" "}"
  "[" "]"
] @rainbow.bracket
