; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/zig/rainbows.scm.
; Forked for ned. Original query follows the provenance header.
[
  (address_space)
  (arguments)
  (array_type)
  (asm_expression)
  (asm_input_item)
  (asm_output_item)
  (block)
  (byte_alignment)
  (calling_convention)
  (enum_declaration)
  (error_set_declaration)
  (index_expression)
  (initializer_list)
  (link_section)
  (opaque_declaration)
  (parameters)
  (parenthesized_expression)
  (pointer_type)
  (slice_type)
  (struct_declaration)
  (switch_expression)
  (union_declaration)
] @rainbow.scope

[
  "(" ")"
  "{" "}"
  "[" "]"
] @rainbow.bracket
