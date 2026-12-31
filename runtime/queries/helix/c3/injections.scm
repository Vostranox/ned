; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/c3/injections.scm.
([
  (line_comment)
  (block_comment)
] @injection.content
  (#set! injection.language "comment"))