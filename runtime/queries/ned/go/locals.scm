; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/go/locals.scm.
; Forked for ned. Original query follows the provenance header.

[
  (function_declaration)
  (method_declaration)
  (func_literal)
  (type_declaration)
  (block)
] @local.scope

(parameter_declaration (identifier) @local.definition.variable.parameter)
(variadic_parameter_declaration (identifier) @local.definition.variable.parameter)

(const_declaration
 (const_spec
  name: (identifier) @local.definition.constant))

(var_spec
 name: (identifier) @local.definition.variable)

(short_var_declaration
 left: (expression_list (identifier) @local.definition.variable))

(range_clause
 left: (expression_list (identifier) @local.definition.variable))

(type_switch_statement
 alias: (expression_list (identifier) @local.definition.variable))

(identifier) @local.reference

; Struct literal keys parse as identifiers but name fields.
(keyed_element . (literal_element (identifier) @_))
