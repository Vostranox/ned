; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/kconfig/locals.scm.
[
  (symbol)
  (string)
] @local.reference

[
  (config)
  (menuconfig)
  (choice)
  (comment_entry)
  (menu)
  (if)
] @local.scope

(type_definition (string) @local.definition.type)
(type_definition (input_prompt (string) @local.definition.type))
(type_definition_default (expression (string) @local.definition.type))
