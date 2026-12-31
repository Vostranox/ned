; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/fish/injections.scm.
; Forked for ned. Original query follows the provenance header.
((comment) @injection.content
 (#set! injection.language "comment"))

(command
  name: (word) @_command (#any-of? @_command "jq" "jaq")
  argument: [(double_quote_string) (single_quote_string)] @injection.content
  (#set! injection.language "jq"))

(command
  name: (word) @_command (#eq? @_command "nu")
  argument: (word) @_flag (#match? @_flag "^-.*c$")
  argument: [(single_quote_string) (double_quote_string)] @injection.content
  (#set! injection.language "nu")
)
