; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/git-commit/injections.scm.
; Forked for ned. Original query follows the provenance header.
((diff) @injection.content
 (#set! injection.language "diff"))

((rebase_command) @injection.content
 (#set! injection.include-children)
 (#set! injection.language "git-rebase"))
