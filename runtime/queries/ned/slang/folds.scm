; SPDX-License-Identifier: Apache-2.0
; Source: https://github.com/nvim-treesitter/nvim-treesitter, commit 1a4f47b03dfe92d28de7d5654c67327ef008c9e6, runtime/queries/slang/folds.scm.
; Forked for ned. Original query follows the provenance header.
; inherits: hlsl

[
  (interface_specifier)
  (extension_specifier)
  (property_declaration)
  (subscript_declaration)
  (init_declaration)
] @fold
