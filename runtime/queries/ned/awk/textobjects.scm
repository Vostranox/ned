; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/awk/textobjects.scm.
; Forked for ned. Original query follows the provenance header.

(func_def name: (identifier) (block) @function.inside) @function.around

(param_list (_) @parameter.inside) @parameter.around

(args (_) @parameter.inside) @parameter.around

(comment) @comment.inside

(comment)+ @comment.around
