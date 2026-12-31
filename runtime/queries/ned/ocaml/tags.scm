; SPDX-License-Identifier: GPL-3.0-or-later
; Copyright (C) 2026 Vostranox

(let_binding pattern: [(value_name) (parenthesized_operator)] @name .
  (parameter)) @definition.function
(let_binding pattern: [(value_name) (parenthesized_operator)] @name .
  body: [(fun_expression) (function_expression)]) @definition.function
((value_definition (let_binding pattern: (value_name) @name .
  body: (_) @_value) @definition.variable) @_def
 (#has-parent? @_def "compilation_unit" "structure")
 (#not-kind-eq? @_value "fun_expression" "function_expression"))
(external (value_name) @name) @definition.function
(type_binding name: (type_constructor) @name) @definition.type
(module_binding (module_name) @name) @definition.module
(class_binding (class_name) @name) @definition.class
(method_definition (method_name) @name) @definition.method
