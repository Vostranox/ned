; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/cpp/tags.scm.
; Modified: include function bodies, qualified names, destructors and operators.

; inherits: c

(function_declarator
  declarator: (qualified_identifier) @definition.function) @scope.declarator

(function_declarator
  declarator: [(destructor_name) (operator_name)] @definition.method) @scope.declarator

(class_specifier
  name: (type_identifier) @name
  body: (field_declaration_list)) @definition.class

(namespace_definition name: (namespace_identifier) @name) @definition.module
(concept_definition name: (identifier) @definition.interface)
(alias_declaration name: (type_identifier) @definition.type)
