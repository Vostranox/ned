; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/fish/locals.scm.
; Forked for ned. Original query follows the provenance header.

(function_definition) @local.scope

; Only loop bindings are unambiguous. Names in set and read parse as ordinary words.
(for_statement
  variable: (variable_name) @local.definition.variable)

(variable_name) @local.reference
