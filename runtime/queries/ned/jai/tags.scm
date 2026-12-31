; SPDX-License-Identifier: GPL-3.0-or-later
; Copyright (C) 2026 Vostranox

(procedure_declaration name: (identifier) @name) @definition.function
(struct_declaration name: (identifier) @name (struct_or_union "struct")) @definition.struct
(struct_declaration name: (identifier) @name (struct_or_union "union")) @definition.union
(enum_declaration name: (identifier) @name) @definition.enum
; A procedure signature ending in a semicolon (such as #foreign) can be a constant's value.
(const_declaration name: (identifier) @name ":" type: (types)? ":" . (types (procedure))) @definition.function

; Siblings in a compound declaration each need their own range in the index.
((const_declaration name: (identifier) @name @definition.constant
   ":" type: (types)? ":" . [(expressions) (types . (_) @_type)])
 (#not-kind-eq? @_type "procedure"))
