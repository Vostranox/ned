; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/kotlin/locals.scm.
; Forked for ned. Original query follows the provenance header.
[
  (class_declaration)
  (function_declaration)
  (lambda_literal)
  (anonymous_function)
  (control_structure_body)
  (when_entry)
  ; for/while loop variables are declared on the statement, not in its body.
  (for_statement)
] @local.scope

(type_parameter
  (type_identifier) @local.definition.type.parameter)

(parameter
  (simple_identifier) @local.definition.variable.parameter)

(lambda_literal
  (lambda_parameters
    (variable_declaration
      (simple_identifier) @local.definition.variable.parameter)))

(variable_declaration
  (simple_identifier) @local.definition.variable)

(simple_identifier) @local.reference
(type_identifier) @local.reference
(interpolated_identifier) @local.reference

(navigation_suffix
  (simple_identifier) @_)
