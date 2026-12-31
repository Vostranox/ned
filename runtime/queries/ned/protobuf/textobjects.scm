; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/protobuf/textobjects.scm.
; Forked for ned. Original query follows the provenance header.
(message (message_body) @class.inside) @class.around
(enum (enum_body) @class.inside) @class.around
(service (service_body) @class.inside) @class.around

(rpc (message_or_enum_type) @parameter.inside) @function.inside
(rpc (message_or_enum_type) @parameter.around) @function.around

(comment) @comment.inside
(comment)+ @comment.around
