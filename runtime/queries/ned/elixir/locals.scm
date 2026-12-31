; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/elixir/locals.scm.
; Forked for ned. Original query follows the provenance header.
; Only fn introduces an unambiguous scope. Both def and defp parse as ordinary calls.

(anonymous_function) @local.scope

; Leave destructuring to highlights.scm.
(stab_clause
  left: (arguments
    (identifier) @local.definition.variable.parameter))

(stab_clause
  left: (binary_operator
    left: (arguments
      (identifier) @local.definition.variable.parameter)))

(identifier) @local.reference
