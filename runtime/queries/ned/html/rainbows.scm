; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/html/rainbows.scm.
; Forked for ned. Original query follows the provenance header.
[
  (doctype)
  (erroneous_end_tag)
] @rainbow.scope

([
   (element)
   (script_element)
   (style_element)
 ] @rainbow.scope
 (#set! rainbow.include-children))

["<" ">" "<!" "</" "/>"] @rainbow.bracket
