; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/zig/locals.scm.
; Forked for ned. Original query follows the provenance header.
; Leave const and var to highlights.scm because const can also define a type.

[
  (function_declaration)
  (block)
  (for_statement)
  (while_statement)
  (if_statement)
  (catch_expression)
  (switch_case)
] @local.scope

(parameter name: (identifier) @local.definition.variable.parameter)
(payload (identifier) @local.definition.variable.parameter)

(identifier) @local.reference
