; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/nu/textobjects.scm.

(comment) @comment.around

(decl_def) @function.around

(decl_def
  body: (_) @function.inside)

(parameter) @parameter.around
