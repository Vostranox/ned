; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/jsdoc/injections.scm.
; Forked for ned. Original query follows the provenance header.

((document) @injection.content
 (#set! injection.include-children)
 (#set! injection.language "comment"))

((code_block
   (code_block_language) @injection.language
   (code_block_line) @injection.content)
 (#set! injection.combined))