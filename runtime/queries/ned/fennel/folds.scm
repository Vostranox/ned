; SPDX-License-Identifier: Apache-2.0
; Source: https://github.com/nvim-treesitter/nvim-treesitter, commit 1a4f47b03dfe92d28de7d5654c67327ef008c9e6, runtime/queries/fennel/folds.scm.
; Forked for ned. Original query follows the provenance header.
[
  (list)
  (table)
  (sequence)
] @fold

[
  (list_binding)
  (table_binding)
  (sequence_binding)
  (table_metadata)
  (sequence_arguments)
  (let_vars)
  (case_guard_or_special)
  (case_guard)
  (case_catch)
] @fold

[
  (quote_form)
  (unquote_form)
  (local_form)
  (var_form)
  (set_form)
  (global_form)
  (let_form)
  (fn_form)
  (lambda_form)
  (hashfn_form)
  (each_form)
  (collect_form)
  (icollect_form)
  (accumulate_form)
  (for_form)
  (fcollect_form)
  (faccumulate_form)
  (case_form)
  (match_form)
  (case_try_form)
  (match_try_form)
] @fold

(quote_reader_macro
  expression: (_) @fold)

(quasi_quote_reader_macro
  expression: (_) @fold)
