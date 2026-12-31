; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/zig/textobjects.scm.
; Forked for ned. Original query follows the provenance header.
(function_declaration
  body: (_) @function.inside) @function.around

(test_declaration (_) (block) @test.inside) @test.around

(variable_declaration (identifier) (struct_declaration
    (_) @class.inside)) @class.around

(variable_declaration (identifier) (enum_declaration
    (_) @class.inside)) @class.around

(variable_declaration (identifier) (enum_declaration
    (_) @class.inside)) @class.around

(parameters
  ((_) @parameter.inside . ","? @parameter.around) @parameter.around)

(arguments
  ((_) @parameter.inside . ","? @parameter.around) @parameter.around)

(comment) @comment.inside
(comment)+ @comment.around
