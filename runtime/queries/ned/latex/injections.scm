; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/latex/injections.scm.
; Forked for ned. Original query follows the provenance header.
([
   (comment)
   (line_comment)
   (block_comment)
   (comment_environment)
 ] @injection.content (#set! injection.language "comment"))
