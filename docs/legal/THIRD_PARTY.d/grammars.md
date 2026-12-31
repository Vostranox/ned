## helix queries (MPL-2.0)

Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc,
`runtime/queries/<language>/<kind>.scm`. Unmodified: each file keeps its MPL-2.0 licence as a separate
file of the work (file-level copyleft) and starts with an SPDX line and a provenance comment naming its
source path. ned ships highlights, injections, locals, textobjects, tags and rainbows.
It omits Helix's indent queries.

The C and C++ tags queries under `ned/` are adapted for nested definitions and fields.

- `runtime/queries/helix/**`
- `runtime/queries/ned/cmake/highlights.scm`
- `runtime/queries/ned/cmake/injections.scm`
- `runtime/queries/ned/cmake/rainbows.scm`
- `runtime/queries/ned/cmake/textobjects.scm`
- `runtime/queries/ned/comment/highlights.scm`
- `runtime/queries/ned/diff/highlights.scm`
- `runtime/queries/ned/git-commit/highlights.scm`
- `runtime/queries/ned/git-commit/injections.scm`
- `runtime/queries/ned/git-commit/textobjects.scm`
- `runtime/queries/ned/go/highlights.scm`
- `runtime/queries/ned/go/injections.scm`
- `runtime/queries/ned/go/locals.scm`
- `runtime/queries/ned/go/rainbows.scm`
- `runtime/queries/ned/go/tags.scm`
- `runtime/queries/ned/go/textobjects.scm`
- `runtime/queries/ned/json/highlights.scm`
- `runtime/queries/ned/json/injections.scm`
- `runtime/queries/ned/json/rainbows.scm`
- `runtime/queries/ned/json/textobjects.scm`
- `runtime/queries/ned/lua/highlights.scm`
- `runtime/queries/ned/lua/injections.scm`
- `runtime/queries/ned/lua/locals.scm`
- `runtime/queries/ned/lua/rainbows.scm`
- `runtime/queries/ned/lua/tags.scm`
- `runtime/queries/ned/lua/textobjects.scm`
- `runtime/queries/ned/regex/highlights.scm`
- `runtime/queries/ned/regex/rainbows.scm`
- `runtime/queries/ned/toml/highlights.scm`
- `runtime/queries/ned/toml/injections.scm`
- `runtime/queries/ned/toml/rainbows.scm`
- `runtime/queries/ned/toml/tags.scm`
- `runtime/queries/ned/toml/textobjects.scm`
- `runtime/queries/ned/yaml/highlights.scm`
- `runtime/queries/ned/yaml/injections.scm`
- `runtime/queries/ned/yaml/rainbows.scm`
- `runtime/queries/ned/yaml/textobjects.scm`
- `runtime/queries/ned/zig/highlights.scm`
- `runtime/queries/ned/zig/injections.scm`
- `runtime/queries/ned/zig/locals.scm`
- `runtime/queries/ned/zig/rainbows.scm`
- `runtime/queries/ned/zig/tags.scm`
- `runtime/queries/ned/zig/textobjects.scm`
- `runtime/queries/ned/c/tags.scm`
- `runtime/queries/ned/cpp/tags.scm`

## nvim-treesitter queries (Apache-2.0)

Source: https://github.com/nvim-treesitter/nvim-treesitter, commit 1a4f47b03dfe92d28de7d5654c67327ef008c9e6
(`main`), `runtime/queries/<language>/<kind>.scm`. Unmodified apart from the SPDX line and the provenance
comment each file starts with: the folds of every shipped language, HLSL's highlights, injections and
locals with the C and C++ files they inherit, and Slang's locals, which inherit HLSL's,
evaluated through ned's compat predicates.

- `runtime/queries/nvim/**`
- `runtime/queries/ned/bash/folds.scm`
- `runtime/queries/ned/c/folds.scm`
- `runtime/queries/ned/c/highlights.scm`
- `runtime/queries/ned/c/injections.scm`
- `runtime/queries/ned/c/locals.scm`
- `runtime/queries/ned/cmake/folds.scm`
- `runtime/queries/ned/cpp/folds.scm`
- `runtime/queries/ned/cpp/highlights.scm`
- `runtime/queries/ned/cpp/injections.scm`
- `runtime/queries/ned/cpp/locals.scm`
- `runtime/queries/ned/diff/folds.scm`
- `runtime/queries/ned/glsl/folds.scm`
- `runtime/queries/ned/go/folds.scm`
- `runtime/queries/ned/hlsl/folds.scm`
- `runtime/queries/ned/hlsl/highlights.scm`
- `runtime/queries/ned/hlsl/injections.scm`
- `runtime/queries/ned/hlsl/locals.scm`
- `runtime/queries/ned/json/folds.scm`
- `runtime/queries/ned/lua/folds.scm`
- `runtime/queries/ned/python/folds.scm`
- `runtime/queries/ned/slang/folds.scm`
- `runtime/queries/ned/slang/locals.scm`
- `runtime/queries/ned/toml/folds.scm`
- `runtime/queries/ned/yaml/folds.scm`
- `runtime/queries/ned/zig/folds.scm`

## tree-sitter grammars (MIT; WTFPL)

Generated C sources and headers of each grammar at the revision helix pins (HLSL: the revision
nvim-treesitter pins), with the upstream licence file and a `PROVENANCE.toml` (upstream, revision,
licence, fetch command, SHA-256 of every file). Unmodified except tree-sitter-markdown's block scanner and
tree-sitter-python's scanner, patched so their serialized state stays inside tree-sitter's 1 KiB buffer
(tree-sitter-grammars/tree-sitter-markdown#243; `vendor/grammars/markdown/patches/`,
`vendor/grammars/python/patches/`). WTFPL, the licence of tree-sitter-gitcommit, is GPL-compatible.

- `vendor/grammars/**`

| Grammar | Upstream | Revision | Licence |
|---|---|---|---|
| bash | github.com/tree-sitter/tree-sitter-bash | `a06c2e4415e9bc0346c6b86d401879ffb44058f7` | MIT |
| c | github.com/tree-sitter/tree-sitter-c | `b780e47fc780ddc8da13afa35a3f4ed5c157823d` | MIT |
| cmake | github.com/uyha/tree-sitter-cmake | `c7b2a71e7f8ecb167fad4c97227c838439280175` | MIT |
| comment | github.com/stsewd/tree-sitter-comment | `66272d2b6c73fb61157541b69dd0a7ce7b42a5ad` | MIT |
| cpp | github.com/tree-sitter/tree-sitter-cpp | `8b5b49eb196bec7040441bee33b2c9a4838d6967` | MIT |
| diff | github.com/the-mikedavis/tree-sitter-diff | `2520c3f934b3179bb540d23e0ef45f75304b5fed` | MIT |
| gitcommit | github.com/gbprod/tree-sitter-gitcommit | `49715a9e6f19ce3d33b875aacdd6ad8ddaee0ffe` | WTFPL |
| glsl | github.com/theHamsta/tree-sitter-glsl | `24a6c8ef698e4480fecf8340d771fbcb5de8fbb4` | MIT |
| go | github.com/tree-sitter/tree-sitter-go | `2346a3ab1bb3857b48b29d779a1ef9799a248cd7` | MIT |
| hlsl | github.com/tree-sitter-grammars/tree-sitter-hlsl | `bab9111922d53d43668fabb61869bec51bbcb915` | MIT |
| json | github.com/tree-sitter/tree-sitter-json | `001c28d7a29832b06b0e831ec77845553c89b56d` | MIT |
| lua | github.com/tree-sitter-grammars/tree-sitter-lua | `10fe0054734eec83049514ea2e718b2a56acd0c9` | MIT |
| markdown, markdown_inline | github.com/tree-sitter-grammars/tree-sitter-markdown | `f969cd3ae3f9fbd4e43205431d0ae286014c05b5` | MIT |
| python | github.com/tree-sitter/tree-sitter-python | `293fdc02038ee2bf0e2e206711b69c90ac0d413f` | MIT |
| regex | github.com/tree-sitter/tree-sitter-regex | `b2ac15e27fce703d2f37a79ccd94a5c0cbe9720b` | MIT |
| rust | github.com/tree-sitter/tree-sitter-rust | `77a3747266f4d621d0757825e6b11edcbf991ca5` | MIT |
| slang | github.com/Vostranox/tree-sitter-slang (fork of github.com/tree-sitter-grammars/tree-sitter-slang) | `1d165c8ed6158d77a9ca940b2414b63e9e122f51` | MIT |
| toml | github.com/tree-sitter-grammars/tree-sitter-toml | `64b56832c2cffe41758f28e05c756a3a98d16f41` | MIT |
| yaml | github.com/ikatyang/tree-sitter-yaml | `0e36bed171768908f331ff7dff9d956bae016efb` | MIT |
| zig | github.com/tree-sitter-grammars/tree-sitter-zig | `6479aa13f32f701c383083d8b28360ebd682fb7d` | MIT |
