; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/go/rainbows.scm.
; Forked for ned. Original query follows the provenance header.
[
  (import_spec_list)
  (const_declaration)
  (var_declaration)
  (type_parameter_list)
  (parameter_list)
  (type_declaration)
  (parenthesized_type)
  (type_arguments)
  (array_type)
  (implicit_length_array_type)
  (slice_type)
  (field_declaration_list)
  (interface_type)
  (map_type)
  (block)
  (expression_switch_statement)
  (type_switch_statement)
  (select_statement)
  (parenthesized_expression)
  (argument_list)
  (index_expression)
  (slice_expression)
  (type_assertion_expression)
  (type_conversion_expression)
  (literal_value)
] @rainbow.scope

[
  "(" ")"
  "[" "]"
  "{" "}"
] @rainbow.bracket
