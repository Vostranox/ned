; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/kdl/tags.scm.
; Modified: Captures whole nodes for nesting and includes leaf nodes.

(node !children (identifier) @name) @definition.field
(node (identifier) @name children: (node_children)) @definition.struct
