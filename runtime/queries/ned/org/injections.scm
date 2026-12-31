; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/org/injections.scm.
; Forked for ned. Original query follows the provenance header.
(block parameter: (expr) @injection.language
  (contents) @injection.content
  (#set! injection.include-children))

