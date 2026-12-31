; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/kotlin/textobjects.scm.
; Forked for ned. Original query follows the provenance header.
(function_declaration
  (function_body)? @function.inside) @function.around

; The grammar has no separate constructor body node.
(secondary_constructor) @function.around

(class_declaration
  (class_body)? @class.inside) @class.around

(class_declaration
  (enum_class_body) @class.inside) @class.around

[
  (line_comment)
  (multiline_comment)
] @comment.inside

(line_comment)+ @comment.around

(multiline_comment) @comment.around

(enum_entry) @entry.around
(lambda_literal) @entry.around
(property_declaration) @entry.around
(object_declaration) @entry.around
(assignment) @entry.around

; Annotated parameters may not match correctly.
(function_value_parameters
  ((_) @parameter.inside . ","? @parameter.around) @parameter.around)

(primary_constructor
  ((_)@parameter.inside . ","? @parameter.around) @parameter.around)

(function_type_parameters
  ((_)@parameter.inside . ","? @parameter.around) @parameter.around)

(value_arguments
  ((_)@parameter.inside . ","? @parameter.around) @parameter.around)

(lambda_parameters
  ((_) @parameter.inside . ","? @parameter.around) @parameter.around)
