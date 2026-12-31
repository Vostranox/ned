; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/haskell/tags.scm.
; Forked for ned. Original query follows the provenance header.
(function name: (variable) @name) @definition.function
(signature name: (variable) @name) @definition.function
(data_type name: (name) @name) @definition.struct
(newtype name: (name) @name) @definition.struct
(type_synomym name: (name) @name) @definition.type
(class name: (name) @name) @definition.interface
(header module: (module (module_id) @name)) @definition.module
