; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/julia/locals.scm.
; Forked for ned. Original query follows the provenance header.

(const_statement
  (assignment
    . (identifier) @local.definition.constant))

(argument_list
  (identifier) @local.definition.variable.parameter)

(argument_list
  (assignment
    . (identifier) @local.definition.variable.parameter))

(argument_list
  (splat_expression
    (identifier) @local.definition.variable.parameter))

(argument_list
  (typed_expression
    . (identifier) @local.definition.variable.parameter))

(arrow_function_expression
  .
  (identifier) @local.definition.variable.parameter)

(identifier) @local.reference

; Preserve call, field and keyword highlights even when a local shares the name.
(call_expression
  . (identifier) @_)
(field_expression
  (_)
  (identifier) @_)
(call_expression
  (argument_list
    (assignment
      . (identifier) @_)))

[
  (for_statement)
  (while_statement)
  (try_statement)
  (catch_clause)
  (finally_clause)
  (let_statement)
  (quote_statement)
  (do_clause)
  (function_definition)
  (macro_definition)
] @local.scope

