; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/c/tags.scm.
; Modified: a definition's range includes its body so nested tags keep their enclosing names; fields and
; methods are listed; a struct, enum or union counts only with its body.

(function_declarator declarator: (identifier) @definition.function) @scope.declarator
(function_declarator declarator: (field_identifier) @definition.method) @scope.declarator

; The innermost declarator identifies the field even in arrays and pointers to functions.
((field_identifier) @definition.field
 (#has-parent? @definition.field "field_declaration" "pointer_declarator" "array_declarator"
                                 "attributed_declarator" "parenthesized_declarator" "reference_declarator"))

(preproc_function_def name: (identifier) @definition.function)
(preproc_def name: (identifier) @definition.constant)
(type_definition declarator: (type_identifier) @definition.type)

(struct_specifier name: (type_identifier) @name body: (field_declaration_list)) @definition.struct
(enum_specifier name: (type_identifier) @name body: (enumerator_list)) @definition.enum
(union_specifier name: (type_identifier) @name body: (field_declaration_list)) @definition.struct
