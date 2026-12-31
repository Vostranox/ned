; SPDX-License-Identifier: MPL-2.0
; Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc, runtime/queries/haskell/textobjects.scm.
; Forked for ned. Original query follows the provenance header.
(comment) @comment.inside
(comment)+ @comment.around

(newtype
	(newtype_constructor
		(_) @class.inside)) @class.around
(data_type
	constructors: (_) @class.inside) @class.around
(decl/function
	(match expression:(_) @function.inside)) @function.around
(lambda
	expression:(_) @function.inside) @function.around

(decl/function
	patterns: (patterns
		(_) @parameter.inside))

(expression/lambda
	patterns: (patterns
	(_) @parameter.inside))

(decl/function
	(infix
		(pattern) @parameter.inside))
