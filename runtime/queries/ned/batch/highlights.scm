; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/batch/highlights.scm.
; Modified for Emacs's bat-mode (`bat-font-lock-keywords`, case-insensitive): its builtin commands, its
; control-flow keywords and warnings for Unix commands.
; The grammar hides keywords inside statements. Capture the whole statement first,
; then clear the keyword face on operands.

(comment) @comment
(label) @label.batch

(echo_off) @function.builtin
"@" @punctuation.special

(set_keyword) @function.builtin
(variable_name) @variable
(set_option) @type
(assignment_literal) @string
(arithmetic_expression) @string
(variable_assignment "\"" @string)

(if_stmt) @keyword.control.conditional
(for_stmt) @keyword.control.repeat
(goto_stmt) @keyword
(call_stmt) @keyword.function
(setlocal_stmt) @function.builtin
(endlocal_stmt) @function.builtin
(exit_stmt) @keyword

(comparison_op) @operator
((comparison_op) @keyword.operator
 (#match? @keyword.operator "^[A-Za-z]+$"))
(redirect_op) @operator
(fd_redirect) @operator
["|" "&&" "||" "&" "="] @operator
["(" ")" "[" "]"] @punctuation.bracket

(command_name) @none
((command_name) @function.builtin
 (#match? @function.builtin "(?i)^(assoc|at|attrib|cd|cls|color|copy|date|del|dir|doskey|echo|endlocal|erase|fc|find|findstr|format|ftype|label|md|mkdir|more|move|net|path|pause|popd|prompt|pushd|rd|ren|rename|replace|rmdir|set|setlocal|setx|shift|sort|subst|time|title|tree|type|ver|vol|xcopy)$"))
((command_name) @keyword
 (#match? @keyword "(?i)^(cmd|start)$"))
((command_name) @warning
 (#match? @warning "(?i)^(bash|cat|cp|fgrep|grep|ls|sed|sh|mv|rm)$"))

(variable_reference) @variable

(for_set_literal) @string
(for_variable) @variable.parameter
(for_options) @type
(if_option) @type

(string) @string
(integer) @constant.numeric
(command_option) @type
(argument_value) @none
(bracketed_literal) @none
((argument_value) @type
 (#match? @type "^[-/]+\\w"))
((if_stmt . (argument_value) @variable) @_if
 (#match? @_if "(?i)^@?if\\s+(not\\s+)?defined\\s"))
(redirect_target) @string.special

(variable_assignment
  (assignment_value
    (assignment_literal) @constant.builtin.boolean)
  (#any-of? @constant.builtin.boolean "true" "false" "TRUE" "FALSE" "yes" "no"))

(variable_assignment
  (assignment_value
    (assignment_literal) @constant.numeric)
  (#match? @constant.numeric "^\\d+$"))
