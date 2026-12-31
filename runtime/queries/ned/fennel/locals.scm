; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/fennel/locals.scm.
; Forked for ned. Original query follows the provenance header.

[
  (fn_form)
  (lambda_form)
  (hashfn_form)
  (let_form)
  (each_form)
  (for_form)
  (collect_form)
  (icollect_form)
  (fcollect_form)
  (accumulate_form)
  (faccumulate_form)
] @local.scope

(sequence_arguments
  (symbol_binding) @local.definition.variable.parameter)
(sequence_arguments
  (rest_binding
    rhs: (symbol_binding) @local.definition.variable.parameter))

(let_vars
  (binding_pair
    lhs: (symbol_binding) @local.definition.variable))

[
  (local_form)
  (var_form)
  (global_form)
]
  (binding_pair
    lhs: (symbol_binding) @local.definition.variable)

(iter_body
  binding: (symbol_binding) @local.definition.variable)
(for_iter_body
  index: (symbol_binding) @local.definition.variable)
(accumulator_pair
  accumulator_binding: (symbol_binding) @local.definition.variable)

(symbol) @local.reference
