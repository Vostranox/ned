; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/c-sharp/locals.scm.
; Forked for ned. Original query follows the provenance header.

[
  (method_declaration)
  (local_function_statement)
  (constructor_declaration)
  (destructor_declaration)
  (operator_declaration)
  (lambda_expression)
  (anonymous_method_expression)
  (block)
] @local.scope

(parameter
  name: (identifier) @local.definition.variable.parameter)

(variable_declarator
  name: (identifier) @local.definition.variable)

(foreach_statement
  left: (identifier) @local.definition.variable)

(identifier) @local.reference

(member_access_expression
  name: (identifier) @_)

(argument
  name: (identifier) @_)
