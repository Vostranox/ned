; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/graphql/textobjects.scm.
; Copied unmodified below this header.
(type_definition) @class.around

(executable_definition) @function.around

(arguments_definition
  (input_value_definition) @parameter.inside @parameter.movement)

(arguments
  (argument) @parameter.inside @parameter.movement)

(selection
  [(field) (fragment_spread)] @entry.around)

(selection
  (field (selection_set) @entry.inside))

(field_definition
  (_) @entry.inside) @entry.around

(input_fields_definition
  (input_value_definition ) @entry.around)

(enum_value) @entry.around
