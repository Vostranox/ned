; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/svelte/textobjects.scm.
; Copied unmodified below this header.
(element (start_tag) (_)* @xml-element.inside (end_tag))

(element) @xml-element.around

(comment) @comment.around

(snippet_block
  parameters: (snippet_parameters) @parameter.inside) @function.around

(snippet_name) @function.inside
