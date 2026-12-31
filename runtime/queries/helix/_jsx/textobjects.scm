; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/_jsx/textobjects.scm.
; Copied unmodified below this header.
; See runtime/queries/ecma/README.md for more info.

(jsx_self_closing_element) @xml-element.around @xml-element.inside

(jsx_element (jsx_opening_element) (_)* @xml-element.inside (jsx_closing_element))

(jsx_element) @xml-element.around
