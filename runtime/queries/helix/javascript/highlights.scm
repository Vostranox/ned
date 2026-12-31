; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/javascript/highlights.scm.
; Copied unmodified below this header.
; See runtime/queries/ecma/README.md for more info.

; inherits: ecma,_javascript

; `using` / `await using` resource-management declarations (TC39). Kept here
; rather than in shared ecma/ because the pinned typescript grammar has no
; `using` token yet (move to ecma when typescript gains it).
"using" @keyword.storage.modifier
