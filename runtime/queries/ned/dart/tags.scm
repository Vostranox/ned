; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/dart/tags.scm.
; Forked for ned. Original query follows the provenance header.
(class_definition
  name: (identifier) @name) @definition.class
(enum_declaration
  name: (identifier) @name) @definition.enum
(mixin_declaration
  (identifier) @name) @definition.interface
(extension_declaration
  name: (identifier) @name) @definition.class
(function_signature
  name: (identifier) @name) @definition.function
(constructor_signature
  name: (identifier) @name) @definition.function
(type_alias
  "typedef" . (type_identifier) @name) @definition.type
