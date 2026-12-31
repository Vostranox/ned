; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/typescript/rainbows.scm.
; Copied unmodified below this header.
; inherits: ecma

[
  (import_require_clause)
  (enum_body)
  (lookup_type)
  (parenthesized_type)
  (object_type)
  (type_parameters)
  (index_signature)
  (array_type)
  (tuple_type)
] @rainbow.scope

(type_arguments ["<" ">"] @rainbow.bracket) @rainbow.scope

[
  "{|" "|}"
] @rainbow.bracket
