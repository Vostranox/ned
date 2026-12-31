; SPDX-License-Identifier: Apache-2.0
; Source: https://github.com/nvim-treesitter/nvim-treesitter, commit 1a4f47b03dfe92d28de7d5654c67327ef008c9e6, runtime/queries/latex/folds.scm.
; Forked for ned. Original query follows the provenance header.
[
  (chapter)
  (part)
  (section)
  (subsection)
  (subsubsection)
  (paragraph)
  (subparagraph)
  (generic_environment)
  (math_environment)
  (comment_environment)
  (block_comment)
  (displayed_equation)
] @fold
