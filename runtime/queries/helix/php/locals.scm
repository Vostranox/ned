; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/php/locals.scm.
; Copied unmodified below this header.
; Scopes

[
  (function_definition)
  (method_declaration)
  (anonymous_function)
  (arrow_function)
  (compound_statement)
] @local.scope

; Definitions

; PHP variables are `variable_name` ($foo); parameters share that node type so
; references match by text including the leading `$`.
(simple_parameter
  name: (variable_name) @local.definition.variable.parameter)
(variadic_parameter
  name: (variable_name) @local.definition.variable.parameter)
(property_promotion_parameter
  name: (variable_name) @local.definition.variable.parameter)

; References

(variable_name) @local.reference
