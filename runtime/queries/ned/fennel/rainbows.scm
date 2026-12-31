; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/fennel/rainbows.scm.
; Forked for ned. Original query follows the provenance header.
[ "(" ")" "[" "]" "{" "}" ] @rainbow.bracket
[
  (quote_form)
  (unquote_form)

  (local_form)
  (var_form)
  (set_form)
  (global_form)

  (let_form)
  (let_vars)

  (fn_form)
  (lambda_form)
  (hashfn_form)

  (case_form)
  (case_catch)
  (case_guard)
  (case_guard_or_special)
  (match_form)

  (case_try_form)
  (match_try_form)

  (each_form)
  (iter_body)

  (if_form)

  (import_macros_form)

  (macro_form)

  (list)
  (list_binding)
  (sequence)
  (sequence_binding)
  (sequence_arguments)
  (table)
  (table_binding)
  (table_metadata)
] @rainbow.scope
