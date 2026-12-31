; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/gdscript/tags.scm.
; Modified for the definition index.

(class_definition (name) @name) @definition.class

(function_definition (name) @name) @definition.function

(class_name_statement (name) @name) @definition.class
(constructor_definition "_init" @name) @definition.method
(enum_definition name: (name) @name) @definition.enum
(signal_statement (name) @name) @definition.event
