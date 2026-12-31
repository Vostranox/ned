; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/dart/rainbows.scm.
; Forked for ned. Original query follows the provenance header.
[
  (configuration_uri_condition)
  (class_body)
  (block)
  (arguments)
  (list_literal)
  (formal_parameter_list)
  (optional_formal_parameters)
  (parameter_type_list)
  (record_type)
  (template_substitution)
  (index_selector)
  (if_statement)
  (assertion_arguments)
] @rainbow.scope

["(" ")" "[" "]" "{" "}"] @rainbow.bracket
