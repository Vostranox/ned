; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/llvm/locals.scm.

(function_body) @local.scope

(argument
  (value (var (local_var) @local.definition.variable.parameter)))

(local_var) @local.reference
