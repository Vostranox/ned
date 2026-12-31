; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/ini/tags.scm.
; Modified: Captures the whole section for nesting and includes settings.

(section (section_name (text) @name)) @definition.section
(setting (setting_name) @name) @definition.field
