; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/meson/highlights.scm.
; Copied unmodified below this header.
(comment) @comment

(number) @constant.numeric.integer
(bool) @constant.builtin.boolean
(string) @string
(escape_sequence) @constant.character.escape

[
  "(" ")" "[" "]" "{" "}"
] @punctuation.bracket

[
  "," "." ":"
] @punctuation.delimiter

[
  "=" "==" "!=" "+" "+=" "-=" "/" "/=" "<" ">" ">=" "?"
] @operator

[
  "and" "or" "not" "in"
] @keyword.operator

[
  "if" "elif" "else" "endif"
] @keyword.control.conditional

[
  "foreach" "endforeach"
  (keyword_break)
  (keyword_continue)
] @keyword.control.repeat

; Format-string placeholder `@var@`.
"@" @punctuation.special

(identifier) @variable

; Command calls: `project(...)`, `executable(...)`.
(normal_command
  command: (identifier) @function)

; Member access vs. method call. A plain `obj.prop` is a member; an
; `obj.method(...)` additionally carries the call's `function:` field, so the
; later, more specific rule reclaims it as @function.method.
(expression_statement
  property: (identifier) @variable.other.member)
(expression_statement
  property: (identifier) @function.method
  function: (_))

; Dictionary / keyword-argument keys.
(pair
  key: (identifier) @variable.other.member)
