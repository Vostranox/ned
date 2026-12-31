; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/regex/rainbows.scm.
; Forked for ned. Original query follows the provenance header.
[
  (lookaround_assertion)
  (inline_flags_group)
  (character_class)
  (anonymous_capturing_group)
  (named_capturing_group)
  (non_capturing_group)
  (count_quantifier)
  (character_class_escape)
] @rainbow.scope

[
  "(?" "(?:"
  "(?<" "(?P<" "(?P=" ">"
  "(" ")"
  "[" "[:" ":]" "]"
  "{" "}"
] @rainbow.bracket
