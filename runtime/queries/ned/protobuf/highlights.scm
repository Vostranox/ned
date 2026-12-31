; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/protobuf/highlights.scm.
; Forked for ned. Original query follows the provenance header.
[
  "syntax"
  "edition"
  "package"
  "option"
  "import"
  "service"
  "rpc"
  "returns"
  "message"
  "map"
  "enum"
  "oneof"
  "repeated"
  "optional"
  "required"
  "reserved"
  "to"
  "stream"
  "extend"
] @keyword

[
  (key_type)
  (type)
  (message_or_enum_type)
] @type.builtin

[
  (enum_name)
  (message_name)
  (service_name)
  (rpc_name)
] @type

[
  (field_name)
  (option_name)
] @variable.other.member
(enum_variant_name) @type.enum.variant

(full_ident) @namespace

(int_lit) @constant.numeric.integer
(float_lit) @constant.numeric.float
(bool) @constant.builtin.boolean
(string) @string

(block_lit) @constant

(comment) @comment

[
  "("
  ")"
  "["
  "]"
  "{"
  "}"
]  @punctuation.bracket

"=" @operator

";" @punctuation.delimiter
