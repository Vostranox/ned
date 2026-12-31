; SPDX-License-Identifier: GPL-3.0-or-later
; Copyright (C) 2026 Vostranox

(func_definition (func_header name: (ident) @name)) @definition.function
(macro_declaration (macro_header name: (_) @name)) @definition.macro
(struct_declaration name: (type_ident) @name) @definition.struct
(bitstruct_declaration name: (type_ident) @name) @definition.struct
(enum_declaration name: (type_ident) @name) @definition.enum
(interface_declaration name: (type_ident) @name) @definition.interface
(typedef_declaration name: (type_ident) @name) @definition.type
(const_declaration name: (const_ident) @name) @definition.constant
(alias_declaration name: (type_ident) @name) @definition.type
