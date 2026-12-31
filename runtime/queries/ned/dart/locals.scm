; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/dart/locals.scm.
; Forked for ned. Original query follows the provenance header.

[
 (function_body)
 (function_expression_body)
 (block)
 (for_statement)
 (try_statement)
 (catch_clause)
 (finally_clause)
] @local.scope

(formal_parameter
 name: (identifier) @local.definition.variable.parameter)

(for_loop_parts
 name: (identifier) @local.definition.variable)

(initialized_variable_definition
 name: (identifier) @local.definition.variable)

(identifier) @local.reference

; Member names also parse as plain identifiers.
(unconditional_assignable_selector
 (identifier) @_)
(conditional_assignable_selector
 (identifier) @_)
