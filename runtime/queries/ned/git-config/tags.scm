; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/git-config/tags.scm.
; Modified: Captures the section body for nesting, names subsections and includes keys.

(section (section_header (section_name) @name .)) @definition.section
(section (section_header (subsection_name) @name)) @definition.section
(variable (name) @name) @definition.field
