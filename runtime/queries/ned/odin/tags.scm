; SPDX-License-Identifier: GPL-3.0-or-later
; Copyright (C) 2026 Vostranox

(package_declaration (identifier) @name) @definition.module
(procedure_declaration (identifier) @name "::") @definition.function
(overloaded_procedure_declaration (identifier) @name "::") @definition.function
(struct_declaration (identifier) @name "::") @definition.struct
(bit_field_declaration (identifier) @name "::") @definition.struct
(union_declaration (identifier) @name "::") @definition.type
(enum_declaration (identifier) @name "::") @definition.enum
(const_declaration (identifier) @name "::") @definition.constant
