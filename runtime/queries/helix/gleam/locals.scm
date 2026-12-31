; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/gleam/locals.scm.
(function) @local.scope

(case_clause) @local.scope

(function_parameter name: (identifier) @local.definition.variable.parameter)

(identifier) @local.reference
