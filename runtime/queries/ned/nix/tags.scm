; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/nix/tags.scm.
; Forked for ned. Original query follows the provenance header.

; Only the final attribute names the definition.
(binding
  attrpath: (attrpath
    attr: (identifier) @name .)
  expression: (_)) @definition.constant

(binding
  attrpath: (attrpath
    attr: (identifier) @name .)
  expression: (function_expression)) @definition.function

(inherit
  attrs: (inherited_attrs attr: (identifier) @name)) @definition.constant

(inherit_from
  attrs: (inherited_attrs attr: (identifier) @name)) @definition.constant

(variable_expression
  name: (identifier) @name) @reference.constant

(apply_expression
  function: (variable_expression
    name: (identifier) @name)) @reference.call

(apply_expression
  function: (select_expression
    attrpath: (attrpath
      attr: (identifier) @name .))) @reference.call

(select_expression
  attrpath: (attrpath
    attr: (identifier) @name .)) @reference.constant
