; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/janet/rainbows.scm.
; Forked for ned. Original query follows the provenance header.
[
  (par_arr_lit)
  (par_tup_lit)
  (sqr_arr_lit)
  (sqr_tup_lit)
  (tbl_lit)
  (struct_lit)
  (short_fn_lit)
] @rainbow.scope

[
  "(" "@(" ")"
  "[" "@[" "]"
  "{" "@{" "}"
  "|"
] @rainbow.bracket
