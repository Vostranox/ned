; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/java/locals.scm.
; Forked for ned. Original query follows the provenance header.

[
  (method_declaration)
  (constructor_declaration)
  (compact_constructor_declaration)
  (lambda_expression)
  (for_statement)
  (enhanced_for_statement)
  (block)
] @local.scope

(formal_parameter
  name: (identifier) @local.definition.variable.parameter)
; Varargs wrap the name in a variable_declarator.
(spread_parameter
  (variable_declarator
    name: (identifier) @local.definition.variable.parameter))
(catch_formal_parameter
  name: (identifier) @local.definition.variable.parameter)
(lambda_expression
  parameters: (identifier) @local.definition.variable.parameter)
(inferred_parameters
  (identifier) @local.definition.variable.parameter)

(local_variable_declaration
  (variable_declarator
    name: (identifier) @local.definition.variable))
(enhanced_for_statement
  name: (identifier) @local.definition.variable)

(identifier) @local.reference

(method_invocation
  name: (identifier) @_)
(field_access
  field: (identifier) @_)
(scoped_identifier
  name: (identifier) @_)
