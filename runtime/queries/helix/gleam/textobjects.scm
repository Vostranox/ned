; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/gleam/textobjects.scm.
(function
  parameters: (function_parameters (function_parameter)? @parameter.inside)
  body: (block) @function.inside) @function.around

(anonymous_function
  body: (block) @function.inside) @function.around

((function
   name: (identifier) @_name
   body: (block) @test.inside) @test.around
 (#match? @_name "_test$"))
