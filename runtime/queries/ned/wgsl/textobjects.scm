; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/wgsl/textobjects.scm.
; Forked for ned. Original query follows the provenance header.
(function_declaration
  body: (_) @function.inside) @function.around

(struct_declaration) @class.around

[
  (struct_member)
  (parameter)
  (variable_declaration)
] @parameter.around

(comment) @comment.inside

(comment)+ @comment.around
