; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/julia/tags.scm.
; Forked for ned. Original query follows the provenance header.
; Short-form f(x) = … parses as an assignment.
(function_definition
  (signature
    [
      (call_expression . (identifier) @name)
      (where_expression (call_expression . (identifier) @name))
    ])) @definition.function

((assignment
  . (call_expression . (identifier) @name)) @definition.function)

(macro_definition
  (signature (call_expression . (identifier) @name))) @definition.macro

(module_definition
  name: (identifier) @name) @definition.module

; Both <: Super and {T} can wrap the type name.
(struct_definition
  (type_head [
    (identifier) @name
    (binary_expression . (identifier) @name)
    (parametrized_type_expression . (identifier) @name)
    (binary_expression . (parametrized_type_expression . (identifier) @name))
  ])) @definition.struct

(abstract_definition
  (type_head [
    (identifier) @name
    (binary_expression . (identifier) @name)
    (parametrized_type_expression . (identifier) @name)
    (binary_expression . (parametrized_type_expression . (identifier) @name))
  ])) @definition.type

(primitive_definition
  (type_head [
    (identifier) @name
    (binary_expression . (identifier) @name)
    (parametrized_type_expression . (identifier) @name)
  ])) @definition.type

(const_statement
  (assignment . (identifier) @name)) @definition.constant
