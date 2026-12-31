; SPDX-License-Identifier: Apache-2.0
; Source: https://github.com/nvim-treesitter/nvim-treesitter, commit 1a4f47b03dfe92d28de7d5654c67327ef008c9e6, runtime/queries/cpp/injections.scm.
; Forked for ned. Original query follows the provenance header.
; inherits: c

((comment) @injection.content
  (#lua-match? @injection.content "/[*/][!*/]<?[^a-zA-Z]")
  (#set! injection.language "doxygen"))

(raw_string_literal
  delimiter: (raw_string_delimiter) @injection.language
  (raw_string_content) @injection.content)
