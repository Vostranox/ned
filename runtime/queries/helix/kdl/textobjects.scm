; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/kdl/textobjects.scm.
; Copied unmodified below this header.
(type (_) @test.inside) @test.around

(node
	children: (node_children)? @class.inside) @class.around

(node
	children: (node_children)? @function.inside) @function.around

(node (identifier) @function.movement)

[
	(single_line_comment)
	(multi_line_comment)
] @comment.inside

[
	(single_line_comment)+
	(multi_line_comment)+
] @comment.around

[
	(prop)
	(value)
] @parameter.inside

(value (type) ? (_) @parameter.inside @parameter.movement . ) @parameter.around

