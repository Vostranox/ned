; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/d/locals.scm.

[
  (function_body)
  (function_literal)
  (block_statement)
  (foreach_statement)
  (for_statement)
] @local.scope

; Only the bound name is a direct child. The type has its own node.
(parameter
  (identifier) @local.definition.variable.parameter)

(variable_declaration
  (declarator
    . (identifier) @local.definition.variable))
(auto_declaration
  variable: (identifier) @local.definition.variable)

(foreach_type
  (identifier) @local.definition.variable)

(catch_statement
  (identifier) @local.definition.variable)

(identifier) @local.reference

(property_expression
  (identifier) @_ .)
(named_argument
  (identifier) @_)
