; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/nim/injections.scm.
([(comment (comment_content) @injection.content)
  (block_comment (comment_content) @injection.content)]
 (#set! injection.language "comment"))
