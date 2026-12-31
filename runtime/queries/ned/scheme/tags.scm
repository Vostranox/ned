; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/scheme/tags.scm.
; Forked for ned. Original query follows the provenance header.
(list
  .
  (symbol) @_define
  .
  (list
    .
    [
      (symbol) @name
      ; for curried functions
      (list . (symbol) @name)
      (list . (list . [(symbol) (list)] @name))
    ])
  (#eq? @_define "define")) @definition.function

(list
  .
  (symbol) @_define
  .
  (symbol) @name
  (#eq? @_define "define")) @definition.constant
