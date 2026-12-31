; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/swift/locals.scm.
; Forked for ned. Original query follows the provenance header.
; Upstream: https://github.com/alex-pinkus/tree-sitter-swift/blob/57c1c6d6ffa1c44b330182d41717e6fe37430704/queries/locals.scm
(import_declaration (identifier) @local.definition.namespace)
(function_declaration name: (simple_identifier) @local.definition.function)

; Only name binds a parameter. external_name is the call-site label.
(parameter name: (simple_identifier) @local.definition.variable.parameter)
(lambda_parameter name: (simple_identifier) @local.definition.variable.parameter)

[
 (for_statement)
 (while_statement)
 (repeat_while_statement)
 (do_statement)
 (if_statement)
 (guard_statement)
 (switch_statement)
 (property_declaration)
 (function_declaration)
 (class_declaration)
 (protocol_declaration)
 (lambda_literal)
] @local.scope

(simple_identifier) @local.reference

(call_expression (simple_identifier) @_)
(navigation_suffix (simple_identifier) @_)
(parameter external_name: (simple_identifier) @_)
