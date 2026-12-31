; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/just/textobjects.scm.
; Copied unmodified below this header.
; Specify how to navigate around logical blocks in code

(assert_parameters
  ((_) @parameter.inside . ","? @parameter.around)) @parameter.around

(function
  (expression) @function.inside) @function.around

(function_decl_parameters
  ((_) @parameter.inside . ","? @parameter.around)) @parameter.around

(recipe
  (recipe_body) @function.inside) @function.around

(recipe_parameters
  ((_) @parameter.inside . ","? @parameter.around)) @parameter.around

(recipe_dependency
  (_) @parameter.inside) @parameter.around

(function_call
  (function_call_parameters
    ((_) @parameter.inside . ","? @parameter.around)) @parameter.around) @function.around

(comment) @comment.around
