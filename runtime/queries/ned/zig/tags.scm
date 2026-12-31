; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/zig/tags.scm.
; Forked for ned. Original query follows the provenance header.
(function_declaration
  name: (identifier) @name) @definition.function

(test_declaration
  (string (string_content) @name)) @definition.function

(variable_declaration
  (identifier) @name
  (struct_declaration)) @definition.struct
(variable_declaration
  (identifier) @name
  (enum_declaration)) @definition.enum
(variable_declaration
  (identifier) @name
  (union_declaration)) @definition.struct
(variable_declaration
  (identifier) @name
  (opaque_declaration)) @definition.struct
(variable_declaration
  (identifier) @name
  (error_set_declaration)) @definition.enum

(container_field
  name: (identifier) @name) @definition.field
