; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/scala/injections.scm.
; Forked for ned. Original query follows the provenance header.
([(comment) (block_comment)] @injection.content
 (#set! injection.language "comment"))


; Doobie uses fr, Quill uses infix and Slick uses sqlu.
(interpolated_string_expression 
  interpolator: 
    ((identifier) @interpolator 
     (#any-of? @interpolator "fr" "infix" "sql" "sqlu"))
  (interpolated_string) @injection.content
  (#set! injection.language "sql"))

