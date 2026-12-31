; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/nix/locals.scm.
; Forked for ned. Original query follows the provenance header.
; Nix allows forward references. The resolver works in source order, so they keep @variable.

[
  (function_expression)
  (let_expression)
  (rec_attrset_expression)
] @local.scope

(formal
  name: (identifier) @local.definition.variable.parameter)

(function_expression
  universal: (identifier) @local.definition.variable.parameter)

; Dotted attribute paths do not bind locals.
(let_expression
  (binding_set
    (binding
      attrpath: (attrpath
        attr: (identifier) @local.definition.variable) .)))

(variable_expression
  name: (identifier) @local.reference)

; Keep @function on calls even when a local shares the name.
(apply_expression
  function: (variable_expression
    name: (identifier) @_))
