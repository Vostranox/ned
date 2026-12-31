; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/bash/locals.scm.
; Copied unmodified below this header.
; Scopes

[
  (function_definition)
  (subshell)
] @local.scope

; Definitions

(variable_assignment
  name: (variable_name) @local.definition.variable)

; `local`/`declare`/`export x` etc. bind a bare name.
(declaration_command
  (variable_name) @local.definition.variable)

(for_statement
  variable: (variable_name) @local.definition.variable)

; References

(variable_name) @local.reference
