; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/perl/injections.scm.
; Forked for ned. Original query follows the provenance header.
((comment) @injection.content
 (#set! injection.language "comment"))
((pod) @injection.content
 (#set! injection.language "pod"))
