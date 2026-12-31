; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/batch/tags.scm.
; Modified for bat-mode's imenu (`imenu-generic-expression`, `^:[^:].*`): the labels alone, each named
; without its colon so xref finds both `goto name` and `call :name`.

((label) @definition.function @name
 (#offset! @name 0 1 0 0))
