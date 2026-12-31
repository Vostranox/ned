; SPDX-License-Identifier: GPL-3.0-or-later
; Copyright (C) 2026 Vostranox

(function name: (identifier) @name) @definition.function
(external_function name: (identifier) @name) @definition.function
(type_definition (type_name name: (type_identifier) @name)) @definition.type
(type_alias (type_name name: (type_identifier) @name)) @definition.type
(data_constructor name: (constructor_name) @name) @definition.constructor
(constant name: (identifier) @name) @definition.constant
