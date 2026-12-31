; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/just/tags.scm.
; Modified: Captures the full definition and its name, omitting imports and unexports.

(recipe name: (identifier) @name) @definition.function
(function name: (identifier) @name) @definition.function
(alias alias_name: (identifier) @name) @definition.function
(assignment name: (identifier) @name) @definition.constant
(mod name: (identifier) @name) @definition.module
