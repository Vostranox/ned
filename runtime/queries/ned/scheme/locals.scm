; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/scheme/locals.scm.
; Forked for ned. Original query follows the provenance header.

(list
  .
  (symbol) @_f
  (#any-of? @_f
    "lambda" "λ" "case-lambda"
    "let" "let*" "letrec" "letrec*" "let-values" "let*-values"
    "let-syntax" "letrec-syntax"
    "do")) @local.scope

(list
  .
  (symbol) @_f
  .
  (list)
  (#eq? @_f "define")) @local.scope

(list
  .
  (symbol) @_f
  .
  (list
    (symbol) @local.definition.variable.parameter)
  (#any-of? @_f "lambda" "λ"))

(list
  .
  (symbol) @_f
  .
  (list
    .
    (symbol) ; function name, not a parameter
    (symbol) @local.definition.variable.parameter)
  (#eq? @_f "define"))

(list
  .
  (symbol) @_f
  .
  (list
    (list
      .
      (symbol) @local.definition.variable))
  (#any-of? @_f
    "let" "let*" "letrec" "letrec*" "let-values" "let*-values"
    "let-syntax" "letrec-syntax" "do"))

(list
  .
  (symbol) @_f
  .
  (symbol) @local.definition.variable
  (#eq? @_f "define"))

(symbol) @local.reference

; Keep the leading symbol as a keyword or call target.
(list
  .
  (symbol) @_)
