; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/protobuf/tags.scm.
; Forked for ned. Original query follows the provenance header.
(message_name (identifier) @definition.class)

(enum_name (identifier) @definition.class)

(service_name (identifier) @definition.class)

(rpc_name (identifier) @definition.function)

(enum_variant_name (identifier) @definition.constant)

(field_name (identifier) @definition.constant)
