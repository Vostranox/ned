; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/gomod/highlights.scm.
; Forked for ned. Original query follows the provenance header.
[
  "require"
  "replace"
  "go"
  "toolchain"
  "tool"
  "exclude"
  "retract"
  "module"
] @keyword

"=>" @operator

(comment) @comment

[
(version)
(go_version)
] @string
