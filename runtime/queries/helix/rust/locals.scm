; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/rust/locals.scm.
; Copied unmodified below this header.
; Scopes

[
  (function_item)
  (struct_item)
  (enum_item)
  (union_item)
  (type_item)
  (trait_item)
  (impl_item)
  (closure_expression)
  (block)
] @local.scope

; Definitions

(function_item
  (parameters
    (parameter
      pattern: (identifier) @local.definition.variable.parameter)))

(closure_parameters (identifier) @local.definition.variable.parameter)

; Mutable variables

(let_declaration
  (mutable_specifier)
  pattern: (identifier) @local.definition.variable.mutable)
(mut_pattern
  (mutable_specifier)
  (identifier) @local.definition.variable.mutable)

(parameter
  (mutable_specifier)
  pattern: (identifier) @local.definition.variable.parameter.mutable)

(self_parameter
  (mutable_specifier)
  (self) @local.definition.variable.builtin.mutable)

; References
(self) @local.reference
(identifier) @local.reference

; lifetimes / labels
(lifetime (identifier) @_)
(label (identifier) @_)

; == scoped function calls and function defs ==
; avoid coloring functions as variables
(call_expression
  function: (scoped_identifier
    name: (identifier) @_))
(generic_function
  function: (scoped_identifier
    name: (identifier) @_))

(function_item
  name: (identifier) @_)
(function_signature_item
  name: (identifier) @_)

; == other ==
(enum_variant (identifier) @_)
