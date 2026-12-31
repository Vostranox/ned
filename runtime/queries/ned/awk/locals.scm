; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/awk/locals.scm.
; Forked for ned. Original query follows the provenance header.

(func_def) @local.scope

; AWK uses extra parameters for locals.
(func_def
  (param_list
    (identifier) @local.definition.variable.parameter))

(identifier) @local.reference

(func_call
  name: (identifier) @_)
