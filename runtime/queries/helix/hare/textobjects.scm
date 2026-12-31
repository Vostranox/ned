; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/hare/textobjects.scm.
(function_declaration) @function.around

(function_declaration
  body: (_) @function.inside)

(function_declaration
  (fndec_attrs
    (fndec_attr "@test"))) @test.around

(function_declaration
  (fndec_attrs
    (fndec_attr "@test"))
  body: (_) @test.inside)

(parameter) @parameter.around

(switch_case) @parameter.around

(comment) @comment.inside

(comment)+ @comment.around

(type_declaration) @class.around
