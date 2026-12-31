; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/vhdl/locals.scm.
; Forked for ned. Original query follows the provenance header.

[
  (subprogram_definition)
  (process_statement)
] @local.scope

; Match identifier_list regardless of the constant or generic field label.
(parameter_list_specification
  (interface_list
    (_
      (identifier_list
        (identifier) @local.definition.variable.parameter))))

(signal_declaration
  (identifier_list
    (identifier) @local.definition.variable))
(variable_declaration
  (identifier_list
    (identifier) @local.definition.variable))
(constant_declaration
  (identifier_list
    (identifier) @local.definition.constant))

; Restrict resolution to the base identifier to exclude members.
(name
  (identifier) @local.reference)
