; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/devicetree/highlights.scm.
[
  "/dts-v1/"
  "/memreserve/"
  "/delete-node/"
  "/delete-property/"
  "/omit-if-no-ref/"
  "/incbin/"
  "/include/"
  "/bits/"
  "/plugin/"
] @keyword

[
  "#define"
  "#include"
  "#undef"
  "#if"
  "#ifdef"
  "#ifndef"
  "#elif"
  "#elifdef"
  "#elifndef"
  "#else"
  "#endif"
  "defined"
] @keyword.directive

[
  "!"
  "~"
  "-"
  "+"
  "*"
  "/"
  "%"
  "||"
  "&&"
  "|"
  "^"
  "&"
  "=="
  "!="
  ">"
  ">="
  "<="
  ">"
  "<<"
  ">>"
  "="
  "?"
] @operator

[
  ","
  ";"
  ":"
] @punctuation.delimiter

[
  "("
  ")"
  "{"
  "}"
  "<"
  ">"
] @punctuation.bracket

(string_literal) @string
(byte_string_literal) @string

(integer_literal) @constant.numeric.integer

(identifier) @variable

(call_expression
  function: (identifier) @function)
(preproc_function_def
  name: (identifier) @function.special)

(node
  label: (identifier) @label)
(property
  label: (identifier) @label)
(memory_reservation
  label: (identifier) @label)

(property
  name: (identifier) @property)

(unit_address) @tag

; Capture the label separately or the inner identifier keeps @variable.
(reference) @constant
(reference (identifier) @constant)

(comment) @comment
