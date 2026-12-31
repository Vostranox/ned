; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/cmake/rainbows.scm.
; Forked for ned. Original query follows the provenance header.
[
  (endfunction_command)
  (endif_command)
  (function_command)
  (if_command)
  (normal_command)
  (normal_var)
] @rainbow.scope

[
  "(" ")"
  "{" "}"
] @rainbow.bracket
