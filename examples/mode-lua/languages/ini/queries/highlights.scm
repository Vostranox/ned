; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc,
; runtime/queries/ini/highlights.scm. Modified for the Lua mode example.
; `markup.heading.ini` falls back to `markup.heading` until the package sets its face.

(section_name
  (text) @markup.heading.ini)

(comment) @comment

[
  "["
  "]"
] @punctuation.bracket

"=" @operator

(setting
  (setting_name) @variable.other.member
  ((setting_value) @string)?)
