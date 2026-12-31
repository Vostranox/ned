; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/hcl/textobjects.scm.
; Copied unmodified below this header.
(comment) @comment.inside
(comment)+ @comment.around

(function_arguments
  ((_) @parameter.inside . ","? @parameter.around) @parameter.around)

(attribute
  (_) @entry.inside) @entry.around

(tuple
  (_) @entry.around)
