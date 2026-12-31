; SPDX-License-Identifier: GPL-3.0-or-later
; Copyright (C) 2026 Vostranox

[
  (object_type_definition (name) @name)
  (interface_type_definition (name) @name)
  (scalar_type_definition (name) @name)
  (union_type_definition (name) @name)
  (input_object_type_definition (name) @name)
] @definition.type

(enum_type_definition (name) @name) @definition.enum
(field_definition (name) @name) @definition.field
(directive_definition (name) @name) @definition.function
(operation_definition (name) @name) @definition.function
(fragment_definition (fragment_name (name) @name)) @definition.fragment
