; SPDX-License-Identifier: GPL-3.0-or-later
; Copyright (C) 2026 Vostranox

(function_declaration (identifier) @name (function_body)) @definition.function
(struct_declaration (identifier) @name (aggregate_body)) @definition.struct
(union_declaration (identifier) @name (aggregate_body)) @definition.type
(class_declaration (identifier) @name (aggregate_body)) @definition.class
(interface_declaration (identifier) @name (aggregate_body)) @definition.interface
(enum_declaration (identifier) @name) @definition.enum
(template_declaration (identifier) @name) @definition.type
