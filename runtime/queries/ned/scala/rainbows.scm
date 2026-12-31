; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/scala/rainbows.scm.
; Forked for ned. Original query follows the provenance header.
[
  (access_qualifier)
  (arguments)
  (bindings)
  (block)
  (case_block)
  (case_class_pattern)
  (class_parameters)
  (enum_body)
  (for_expression)
  (match_type)
  (named_tuple_pattern)
  (named_tuple_type)
  (namespace_selectors)
  (parameter_types)
  (parameters)
  (parenthesized_expression)
  (quote_expression)
  (splice_expression)
  (tuple_expression)
  (tuple_pattern)
  (tuple_type)
  (type_arguments)
  (type_lambda)
  (type_parameters)
  (unit)
  (with_template_body)
] @rainbow.scope

[
  "(" ")"
  "{" "}"
  "[" "]"
] @rainbow.bracket
