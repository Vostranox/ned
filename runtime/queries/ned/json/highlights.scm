; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/json/highlights.scm.
; Forked for ned. Original query follows the provenance header.
[
  (true)
  (false)
] @constant.builtin.boolean
(null) @constant.builtin
(number) @constant.numeric

(string) @string
(escape_sequence) @constant.character.escape

(pair
  key: (_) @variable.other.member)

(comment) @comment

["," ":"] @punctuation.delimiter
[
  "["
  "]"
  "{"
  "}"
] @punctuation.bracket
