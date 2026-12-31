; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/wgsl/tags.scm.
; Forked for ned. Original query follows the provenance header.
(struct_declaration
  name: (identifier) @definition.struct)

(function_declaration
  name: (identifier) @definition.function)

(global_variable_declaration
  (variable_declaration
    (variable_identifier_declaration
      name: (identifier) @definition.constant)))
