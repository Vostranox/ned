; SPDX-License-Identifier: GPL-3.0-or-later
; Copyright (C) 2026 Vostranox

(procedure_declaration (block) @function.inside) @function.around
(struct_declaration (struct_or_union (struct_or_union_block) @class.inside)) @class.around
(enum_declaration (enum_field)* @class.inside) @class.around

(block (statement)* @block.inside) @block.around
(named_parameters ((parameter) @parameter.inside . ","? @parameter.around) @parameter.around)

[(comment) (block_comment)] @comment.inside @comment.around
