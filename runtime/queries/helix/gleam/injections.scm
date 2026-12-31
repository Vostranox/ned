; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/gleam/injections.scm.
((comment) @injection.content
 (#set! injection.language "comment"))

((doc_comment_content) @injection.content
 (#set! injection.language "markdown")
 (#set! injection.combined))
