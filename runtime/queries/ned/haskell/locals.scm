; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/haskell/locals.scm.
; Forked for ned. Original query follows the provenance header.
(signature name: (variable) @local.definition.function)
(function name: (variable) @local.definition.function)
(pattern/variable) @local.definition.variable.parameter
(expression/variable) @local.reference
