; SPDX-License-Identifier: GPL-3.0-or-later
; Copyright (C) 2026 Vostranox

[(source_file) (procedure_declaration) (struct_or_union) (enum_declaration) (block)] @local.scope

(procedure_declaration name: (identifier) @local.definition.function)
(struct_declaration name: (identifier) @local.definition.type)
(enum_declaration name: (identifier) @local.definition.type)
(parameter name: (identifier) @local.definition.variable.parameter)
(variable_declaration name: (identifier) @local.definition.variable)
(const_declaration name: (identifier) @local.definition)

(identifier) @local.reference
