; SPDX-License-Identifier: GPL-3.0-or-later
; Copyright (C) 2026 Vostranox

(function_definition name: (identifier) @name) @definition.function

; BUILD rules expose their target as the name keyword of a top-level call.
((module (expression_statement (call arguments: (argument_list
  (keyword_argument name: (identifier) @_key value: (string (string_content) @name))))) @definition.target)
 (#eq? @_key "name"))
