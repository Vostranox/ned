; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/hare/locals.scm.
(sub_unit) @local.scope

(function_declaration) @local.scope
(compound_expression) @local.scope

(function_declaration
  (identifier) @local.definition.function)
(function_declaration
  (parameter (name) @local.definition.variable.parameter))

(identifier) @local.reference

