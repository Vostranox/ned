; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/lua/locals.scm.
; Forked for ned. Original query follows the provenance header.

[
  (chunk)
  (function_declaration)
  (function_definition)
  (do_statement)
  (while_statement)
  (repeat_statement)
  (if_statement)
  (for_statement)
] @local.scope

(parameters
  (identifier) @local.definition.variable.parameter)

; `self` in a method is an implicit parameter.
(parameters
  (identifier) @local.definition.variable.builtin
  (#eq? @local.definition.variable.builtin "self"))

(for_numeric_clause
  name: (identifier) @local.definition.variable)

(for_generic_clause
  (variable_list
    (variable
      (identifier) @local.definition.variable)))

(variable_declaration
  (assignment_statement
    (variable_list
      (variable
        (identifier) @local.definition.variable))))
(variable_declaration
  (variable_list
    (variable
      (identifier) @local.definition.variable)))

(identifier) @local.reference

(dot_index_expression
  field: (identifier) @_)
(method_index_expression
  method: (identifier) @_)
(field
  name: (identifier) @_)
