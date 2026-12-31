; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/gdscript/textobjects.scm.

(class_definition
  (body) @class.inside) @class.around

(function_definition
  (body) @function.inside) @function.around

(lambda (body) @function.inside) @function.around

(parameters 
  [
    (identifier)
    (typed_parameter)
    (default_parameter)    
    (typed_default_parameter)  
  ] @parameter.inside @parameter.around)

(arguments (_expression) @parameter.inside @parameter.around)

[
  (const_statement)
  (variable_statement)
  (pair)
  (enumerator)
] @entry.around

(comment) @comment.inside
(comment)+ @comment.around
