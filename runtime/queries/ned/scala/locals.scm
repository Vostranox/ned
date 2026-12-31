; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/scala/locals.scm.
; Forked for ned. Original query follows the provenance header.

[
  (template_body)
  (function_definition)
  (lambda_expression)
  (for_expression)
  (block)
  (case_clause)
] @local.scope

(function_definition
  name: (identifier) @local.definition.function)

(parameter
  name: (identifier) @local.definition.variable.parameter)
(class_parameter
  name: (identifier) @local.definition.variable.parameter)

(bindings
  (binding
    name: (identifier) @local.definition.variable.parameter))
(lambda_expression
  parameters: (identifier) @local.definition.variable.parameter)

(type_parameters
  name: (identifier) @local.definition.type.parameter)

(val_definition
  pattern: (identifier) @local.definition.variable)
(var_definition
  pattern: (identifier) @local.definition.variable)

(identifier) @local.reference

(field_expression
  field: (identifier) @_)
