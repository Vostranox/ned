; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/erlang/locals.scm.
(attribute
  (stab_clause
    pattern: (arguments (variable)? @local.definition.variable.parameter)
    ; A when clause can bind the return type later.
    body: (variable)? @local.definition.variable.parameter)) @local.scope

((attribute
    name: (atom) @_keyword
    (arguments
      (binary_operator
        left: (call (arguments (variable) @local.definition.variable.parameter))
        operator: "::") @local.scope))
 (#any-of? @_keyword "type" "opaque" "nominal"))

(anonymous_function (stab_clause pattern: (arguments (variable) @local.definition.variable.parameter))) @local.scope

((function_clause
   pattern: (arguments (variable) @local.definition.variable.parameter)) @local.scope
 (#not-match? @local.definition.variable.parameter "^_"))

(variable) @local.reference
(macro (variable)) @_
