; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/typst/textobjects.scm.
; Forked for ned. Original query follows the provenance header.
(let
  pattern: (call)
  value: (_) @function.inside) @function.around

(call
  (group
    ((_) @parameter.inside . ","? @parameter.around) @parameter.around))

(lambda
  pattern: 
    (group
      ((_) @parameter.inside . ","? @parameter.around) @parameter.around)
  value: (_) @function.inside) @function.around

(group
  [
    (tagged (_) @entry.inside)
    (_)
  ] @entry.around)

(comment) @comment.inside

(comment)+ @comment.around
