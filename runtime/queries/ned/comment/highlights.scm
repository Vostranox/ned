; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/comment/highlights.scm.
; Forked for ned. Original query follows the provenance header.
(tag
 (name) @ui.text
 (user)? @constant)

((tag (name) @hint)
 (#any-of? @hint "HINT" "MARK" "PASSED" "STUB" "MOCK" "TIP"))

("text" @hint
 (#any-of? @hint "HINT" "MARK" "PASSED" "STUB" "MOCK" "TIP"))

((tag (name) @info)
 (#any-of? @info "INFO" "NOTE" "TODO" "TO-DO" "PERF" "OPTIMIZE" "PERFORMANCE" "QUESTION" "ASK" "REVIEW" "PR" "CR"))

("text" @info
 (#any-of? @info "INFO" "NOTE" "TODO" "TO-DO" "PERF" "OPTIMIZE" "PERFORMANCE" "QUESTION" "ASK" "REVIEW" "PR" "CR"))

((tag (name) @warning)
 (#any-of? @warning "HACK" "WARN" "WARNING" "TEST" "TEMP"))

("text" @warning
 (#any-of? @warning "HACK" "WARN" "WARNING" "TEST" "TEMP"))

((tag (name) @error)
 (#any-of? @error "BUG" "FIXME" "ISSUE" "XXX" "FIX" "SAFETY" "FIXIT" "FAILED" "DEBUG" "INVARIANT" "COMPLIANCE" "PANIC" "SECURITY"))

("text" @error
 (#any-of? @error "BUG" "FIXME" "ISSUE" "XXX" "FIX" "SAFETY" "FIXIT" "FAILED" "DEBUG" "INVARIANT" "COMPLIANCE" "PANIC" "SECURITY"))

("text" @constant.numeric
 (#match? @constant.numeric "^#[0-9]+$"))

("text" @tag
 (#match? @tag "^[@][a-zA-Z0-9_-]+$"))

(uri) @markup.link.url
