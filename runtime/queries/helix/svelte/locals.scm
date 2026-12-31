; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/svelte/locals.scm.
; Copied unmodified below this header.
(snippet_block) @local.scope

(snippet_parameters
  parameter: (pattern) @local.definition.variable.parameter)

(snippet_name) @local.definition.function

(tag_name) @local.reference
