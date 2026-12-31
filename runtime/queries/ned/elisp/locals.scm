; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/elisp/locals.scm.
; Forked for ned. Original query follows the provenance header.

[
  (function_definition)
  (macro_definition)
] @local.scope

; Only binding forms introduce scopes. The keyword is an anonymous token.
(special_form
  .
  ["lambda" "let" "let*"]) @local.scope

(function_definition
  parameters: (list (symbol) @local.definition.variable.parameter))
(macro_definition
  parameters: (list (symbol) @local.definition.variable.parameter))

(special_form
  .
  "lambda"
  .
  (list (symbol) @local.definition.variable.parameter))

(special_form
  .
  ["let" "let*"]
  .
  (list
    (list
      .
      (symbol) @local.definition.variable)))

(symbol) @local.reference
