; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/nasm/textobjects.scm.
(preproc_multiline_macro
  body: (body) @function.inside) @function.around
(struc_declaration
  body: (struc_declaration_body) @class.inside) @class.around
(struc_instance
  body: (struc_instance_body) @class.inside) @class.around

(preproc_function_def_parameters
  (word) @parameter.inside)
(call_syntax_arguments
  (_) @parameter.inside)
(operand) @parameter.inside

(comment) @comment.inside
(comment)+ @comment.around
