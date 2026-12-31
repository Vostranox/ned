; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/json/textobjects.scm.
; Forked for ned. Original query follows the provenance header.
(pair 
  (_) @entry.inside) @entry.around

(array
  (_) @entry.around)

(comment) @comment.inside
(comment)+ @comment.around
