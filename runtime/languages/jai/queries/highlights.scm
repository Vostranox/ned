; SPDX-License-Identifier: MIT-0
; Adapted from tree-sitter-jai's queries/highlights.scm at 3f8ee754d6531a1672d9e36cd54e81580fcec02c.

(identifier) @variable
((identifier) @variable.builtin (#eq? @variable.builtin "context"))

(import name: (identifier) @namespace)
(parameter name: (identifier) @variable.parameter)
(named_return . (identifier) @variable.parameter)
(member_expression "." (identifier) @variable.other.member)
(struct_or_union_block (variable_declaration name: (identifier) @variable.other.member))
(tagged_union_binding tag: (identifier) @type.enum.variant)

(procedure_declaration name: (identifier) @function)
(call_expression function: (identifier) @function.call)
(call_expression function: (member_expression "." (identifier) @function.method.call))

(types (identifier) @type)
type: (identifier) @type
(member_type (identifier) @type)
(polymorphic_type (types (identifier) @type.parameter))
((identifier) @type.builtin
  (#any-of? @type.builtin "bool" "int" "string" "void" "float" "float32" "float64"
    "s8" "s16" "s32" "s64" "u8" "u16" "u32" "u64" "Type" "Any"))
(struct_declaration name: (identifier) @type)
(enum_declaration name: (identifier) @type.enum)
(enum_field . (identifier) @type.enum.variant)
(const_declaration name: (identifier) @constant)
(const_declaration name: (identifier) @function ":" type: (types)? ":" . (types (procedure)))

["if" "ifx" "then" "else" "case"] @keyword.control.conditional
["for" "while"] @keyword.control.repeat
["break" "continue" "defer" "remove"] @keyword.control
"return" @keyword.control.return
["enum" "enum_flags" "interface" "struct" "union"] @keyword.storage.type
["inline" "no_inline" "using"] @keyword.storage.modifier
["cast" "type_of" "xx"] @keyword.operator
["except" "operator" "push_context"] @keyword
(compiler_directive) @keyword.directive
(compiler_directive directive: (identifier) @keyword.directive)
(import directive: (compiler_directive) @keyword.control.import)
(load directive: (compiler_directive) @keyword.control.import)
["#string" "#char" "#type" "#v2"] @keyword.directive
(note) @attribute

(boolean) @constant.builtin.boolean
[(uninitialized) (null)] @constant.builtin
(integer) @constant.numeric.integer
(float) @constant.numeric.float
[(string) (string_directive)] @string
(escape_sequence) @constant.character.escape

[
  "=" "+" "-" "*" "/" "%" ">" ">=" "<" "<=" "==" "!=" "===" "|" "~" "&" "&~" "^"
  "<<" ">>" "<<<" ">>>" "||" "&&" "!" ".." "+=" "-=" "*=" "/=" "%=" "&=" "|=" "^="
  "<<=" ">>=" "<<<=" ">>>=" "||=" "&&=" ",," "=>" "(.*)"
] @operator
["{" "}" "(" ")" "[" "]"] @punctuation.bracket
["`" "->" "." "," ":" ";"] @punctuation.delimiter

(comment) @comment.line
; A standalone '*' or '/' in comment text also matches the operator pattern.
((block_comment) @comment.block (#set! priority 101))
