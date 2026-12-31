## helix queries of the language packs (MPL-2.0)

Source: https://github.com/helix-editor/helix, commit ba40e547426b0f9896c8bdc699a4ab11f2b37dbc,
`runtime/queries/<language>/<kind>.scm`. Unmodified: each file keeps its MPL-2.0 licence as a separate file
of the work and starts with an SPDX line and a provenance comment naming its source path.
These 41 packs include highlights, injections, locals, textobjects, tags and rainbows, with the files
they inherit (`ecma`, `_javascript`, `_typescript`, `_jsx`, `jsx`). ned omits Helix's indent queries.
Seven inherited parents helix lacks (helix reads a missing parent as empty) are empty
files of ned's own (GPL-3.0-or-later) that say so.

- `runtime/queries/helix/_javascript/**`
- `runtime/queries/helix/_jsx/**`
- `runtime/queries/helix/_typescript/**`
- `runtime/queries/ned/awk/highlights.scm`
- `runtime/queries/ned/awk/injections.scm`
- `runtime/queries/ned/awk/locals.scm`
- `runtime/queries/ned/awk/textobjects.scm`
- `runtime/queries/ned/bibtex/highlights.scm`
- `runtime/queries/ned/c-sharp/highlights.scm`
- `runtime/queries/ned/c-sharp/injections.scm`
- `runtime/queries/ned/c-sharp/locals.scm`
- `runtime/queries/ned/c-sharp/rainbows.scm`
- `runtime/queries/ned/c-sharp/tags.scm`
- `runtime/queries/ned/c-sharp/textobjects.scm`
- `runtime/queries/ned/clojure/highlights.scm`
- `runtime/queries/ned/clojure/injections.scm`
- `runtime/queries/ned/clojure/rainbows.scm`
- `runtime/queries/ned/clojure/tags.scm`
- `runtime/queries/ned/clojure/textobjects.scm`
- `runtime/queries/ned/common-lisp/highlights.scm`
- `runtime/queries/ned/common-lisp/injections.scm`
- `runtime/queries/ned/common-lisp/rainbows.scm`
- `runtime/queries/ned/common-lisp/tags.scm`
- `runtime/queries/ned/common-lisp/textobjects.scm`
- `runtime/queries/helix/css/**`
- `runtime/queries/ned/dart/highlights.scm`
- `runtime/queries/ned/dart/injections.scm`
- `runtime/queries/ned/dart/locals.scm`
- `runtime/queries/ned/dart/rainbows.scm`
- `runtime/queries/ned/dart/tags.scm`
- `runtime/queries/ned/dart/textobjects.scm`
- `runtime/queries/ned/dockerfile/highlights.scm`
- `runtime/queries/ned/dockerfile/injections.scm`
- `runtime/queries/ned/dockerfile/textobjects.scm`
- `runtime/queries/helix/ecma/**`
- `runtime/queries/ned/elisp/highlights.scm`
- `runtime/queries/ned/elisp/locals.scm`
- `runtime/queries/ned/elisp/tags.scm`
- `runtime/queries/ned/elixir/highlights.scm`
- `runtime/queries/ned/elixir/injections.scm`
- `runtime/queries/ned/elixir/locals.scm`
- `runtime/queries/ned/elixir/rainbows.scm`
- `runtime/queries/ned/elixir/tags.scm`
- `runtime/queries/ned/elixir/textobjects.scm`
- `runtime/queries/ned/fennel/highlights.scm`
- `runtime/queries/ned/fennel/locals.scm`
- `runtime/queries/ned/fennel/rainbows.scm`
- `runtime/queries/ned/fish/highlights.scm`
- `runtime/queries/ned/fish/injections.scm`
- `runtime/queries/ned/fish/locals.scm`
- `runtime/queries/ned/fish/textobjects.scm`
- `runtime/queries/ned/gomod/highlights.scm`
- `runtime/queries/ned/gomod/injections.scm`
- `runtime/queries/ned/haskell/highlights.scm`
- `runtime/queries/ned/haskell/injections.scm`
- `runtime/queries/ned/haskell/locals.scm`
- `runtime/queries/ned/haskell/rainbows.scm`
- `runtime/queries/ned/haskell/tags.scm`
- `runtime/queries/ned/haskell/textobjects.scm`
- `runtime/queries/ned/html/highlights.scm`
- `runtime/queries/ned/html/injections.scm`
- `runtime/queries/ned/html/rainbows.scm`
- `runtime/queries/ned/html/textobjects.scm`
- `runtime/queries/ned/janet/highlights.scm`
- `runtime/queries/ned/janet/injections.scm`
- `runtime/queries/ned/janet/rainbows.scm`
- `runtime/queries/ned/java/highlights.scm`
- `runtime/queries/ned/java/injections.scm`
- `runtime/queries/ned/java/locals.scm`
- `runtime/queries/ned/java/rainbows.scm`
- `runtime/queries/ned/java/tags.scm`
- `runtime/queries/ned/java/textobjects.scm`
- `runtime/queries/helix/javascript/**`
- `runtime/queries/ned/jsdoc/highlights.scm`
- `runtime/queries/ned/jsdoc/injections.scm`
- `runtime/queries/helix/jsx/**`
- `runtime/queries/ned/julia/highlights.scm`
- `runtime/queries/ned/julia/injections.scm`
- `runtime/queries/ned/julia/locals.scm`
- `runtime/queries/ned/julia/rainbows.scm`
- `runtime/queries/ned/julia/tags.scm`
- `runtime/queries/ned/julia/textobjects.scm`
- `runtime/queries/ned/kotlin/highlights.scm`
- `runtime/queries/ned/kotlin/injections.scm`
- `runtime/queries/ned/kotlin/locals.scm`
- `runtime/queries/ned/kotlin/rainbows.scm`
- `runtime/queries/ned/kotlin/tags.scm`
- `runtime/queries/ned/kotlin/textobjects.scm`
- `runtime/queries/ned/latex/highlights.scm`
- `runtime/queries/ned/latex/injections.scm`
- `runtime/queries/ned/latex/textobjects.scm`
- `runtime/queries/ned/make/highlights.scm`
- `runtime/queries/ned/make/injections.scm`
- `runtime/queries/ned/nix/highlights.scm`
- `runtime/queries/ned/nix/injections.scm`
- `runtime/queries/ned/nix/locals.scm`
- `runtime/queries/ned/nix/rainbows.scm`
- `runtime/queries/ned/nix/tags.scm`
- `runtime/queries/ned/nix/textobjects.scm`
- `runtime/queries/ned/org/highlights.scm`
- `runtime/queries/ned/org/injections.scm`
- `runtime/queries/ned/perl/highlights.scm`
- `runtime/queries/ned/perl/injections.scm`
- `runtime/queries/ned/perl/rainbows.scm`
- `runtime/queries/ned/perl/tags.scm`
- `runtime/queries/ned/perl/textobjects.scm`
- `runtime/queries/ned/protobuf/highlights.scm`
- `runtime/queries/ned/protobuf/injections.scm`
- `runtime/queries/ned/protobuf/tags.scm`
- `runtime/queries/ned/protobuf/textobjects.scm`
- `runtime/queries/ned/qml/highlights.scm`
- `runtime/queries/ned/qml/injections.scm`
- `runtime/queries/ned/qml/textobjects.scm`
- `runtime/queries/ned/r/highlights.scm`
- `runtime/queries/ned/r/injections.scm`
- `runtime/queries/ned/r/locals.scm`
- `runtime/queries/ned/r/rainbows.scm`
- `runtime/queries/ned/r/tags.scm`
- `runtime/queries/ned/r/textobjects.scm`
- `runtime/queries/ned/ruby/highlights.scm`
- `runtime/queries/ned/ruby/injections.scm`
- `runtime/queries/ned/ruby/locals.scm`
- `runtime/queries/ned/ruby/rainbows.scm`
- `runtime/queries/ned/ruby/tags.scm`
- `runtime/queries/ned/ruby/textobjects.scm`
- `runtime/queries/ned/scala/highlights.scm`
- `runtime/queries/ned/scala/injections.scm`
- `runtime/queries/ned/scala/locals.scm`
- `runtime/queries/ned/scala/rainbows.scm`
- `runtime/queries/ned/scala/tags.scm`
- `runtime/queries/ned/scala/textobjects.scm`
- `runtime/queries/ned/scheme/highlights.scm`
- `runtime/queries/ned/scheme/injections.scm`
- `runtime/queries/ned/scheme/locals.scm`
- `runtime/queries/ned/scheme/rainbows.scm`
- `runtime/queries/ned/scheme/tags.scm`
- `runtime/queries/ned/scheme/textobjects.scm`
- `runtime/queries/ned/sql/highlights.scm`
- `runtime/queries/ned/sql/rainbows.scm`
- `runtime/queries/ned/sql/textobjects.scm`
- `runtime/queries/ned/swift/highlights.scm`
- `runtime/queries/ned/swift/injections.scm`
- `runtime/queries/ned/swift/locals.scm`
- `runtime/queries/ned/swift/rainbows.scm`
- `runtime/queries/ned/swift/tags.scm`
- `runtime/queries/ned/swift/textobjects.scm`
- `runtime/queries/ned/tsq/highlights.scm`
- `runtime/queries/ned/tsq/injections.scm`
- `runtime/queries/ned/tsq/rainbows.scm`
- `runtime/queries/helix/tsx/**`
- `runtime/queries/helix/typescript/**`
- `runtime/queries/ned/typst/highlights.scm`
- `runtime/queries/ned/typst/injections.scm`
- `runtime/queries/ned/typst/tags.scm`
- `runtime/queries/ned/typst/textobjects.scm`
- `runtime/queries/ned/verilog/highlights.scm`
- `runtime/queries/ned/verilog/injections.scm`
- `runtime/queries/ned/verilog/locals.scm`
- `runtime/queries/ned/verilog/textobjects.scm`
- `runtime/queries/ned/vhdl/highlights.scm`
- `runtime/queries/ned/vhdl/locals.scm`
- `runtime/queries/ned/wgsl/highlights.scm`
- `runtime/queries/ned/wgsl/injections.scm`
- `runtime/queries/ned/wgsl/rainbows.scm`
- `runtime/queries/ned/wgsl/tags.scm`
- `runtime/queries/ned/wgsl/textobjects.scm`

## nvim-treesitter folds of the language packs (Apache-2.0)

Source: https://github.com/nvim-treesitter/nvim-treesitter, commit 1a4f47b03dfe92d28de7d5654c67327ef008c9e6,
`runtime/queries/<language>/folds.scm`. Unmodified apart from the SPDX line and the provenance comment each
file starts with: the folds of the packs nvim-treesitter has, with the files they inherit.

- `runtime/queries/ned/bibtex/folds.scm`
- `runtime/queries/ned/c-sharp/folds.scm`
- `runtime/queries/ned/clojure/folds.scm`
- `runtime/queries/ned/common-lisp/folds.scm`
- `runtime/queries/ned/css/folds.scm`
- `runtime/queries/ned/dart/folds.scm`
- `runtime/queries/ned/ecma/folds.scm`
- `runtime/queries/ned/elixir/folds.scm`
- `runtime/queries/ned/fennel/folds.scm`
- `runtime/queries/ned/fish/folds.scm`
- `runtime/queries/ned/haskell/folds.scm`
- `runtime/queries/ned/html/folds.scm`
- `runtime/queries/ned/java/folds.scm`
- `runtime/queries/ned/javascript/folds.scm`
- `runtime/queries/ned/jsx/folds.scm`
- `runtime/queries/ned/julia/folds.scm`
- `runtime/queries/ned/kotlin/folds.scm`
- `runtime/queries/ned/latex/folds.scm`
- `runtime/queries/ned/make/folds.scm`
- `runtime/queries/ned/nix/folds.scm`
- `runtime/queries/ned/perl/folds.scm`
- `runtime/queries/ned/protobuf/folds.scm`
- `runtime/queries/ned/qml/folds.scm`
- `runtime/queries/ned/tsq/folds.scm`
- `runtime/queries/ned/ruby/folds.scm`
- `runtime/queries/ned/scala/folds.scm`
- `runtime/queries/ned/scheme/folds.scm`
- `runtime/queries/ned/sql/folds.scm`
- `runtime/queries/ned/swift/folds.scm`
- `runtime/queries/ned/tsx/folds.scm`
- `runtime/queries/ned/typescript/folds.scm`
- `runtime/queries/ned/typst/folds.scm`
- `runtime/queries/ned/vhdl/folds.scm`
- `runtime/queries/ned/wgsl/folds.scm`

## The packs' grammars, downloaded separately

Each pack's `language.toml` names its grammar's repository and the commit pinned in Helix's
`languages.toml` at `ba40e547426b0f9896c8bdc699a4ab11f2b37dbc`. By default, ned asks before it
fetches the grammar with git and builds it locally. These sources are outside
ned's tree. Their licences are GPL-compatible.

| Grammar | Packs | Upstream | Revision | Licence |
|---|---|---|---|---|
| awk | awk | github.com/Beaglefoot/tree-sitter-awk | `34bbdc7cce8e803096f47b625979e34c1be38127` | MIT |
| bibtex | bibtex | github.com/latex-lsp/tree-sitter-bibtex | `8d04ed27b3bc7929f14b7df9236797dab9f3fa66` | MIT |
| c-sharp | c-sharp | github.com/tree-sitter/tree-sitter-c-sharp | `cac6d5fb595f5811a076336682d5d595ac1c9e85` | MIT |
| clojure | clojure | github.com/sogaiu/tree-sitter-clojure | `e43eff80d17cf34852dcd92ca5e6986d23a7040f` | CC0-1.0 |
| commonlisp | commonlisp | github.com/tree-sitter-grammars/tree-sitter-commonlisp | `32323509b3d9fe96607d151c2da2c9009eb13a2f` | MIT |
| css | css | github.com/tree-sitter/tree-sitter-css | `dda5cfc5722c429eaba1c910ca32c2c0c5bb1a3f` | MIT |
| dart | dart | github.com/UserNobody14/tree-sitter-dart | `a9bdfa3db2fbc9b9f12c93450d04a671f33a5102` | MIT |
| dockerfile | dockerfile | github.com/camdencheek/tree-sitter-dockerfile | `971acdd908568b4531b0ba28a445bf0bb720aba5` | MIT |
| elisp | elisp | github.com/Wilfred/tree-sitter-elisp | `29b4e49275f4a947ce17c8533bc20a1f97768c70` | MIT |
| elixir | elixir | github.com/elixir-lang/tree-sitter-elixir | `7937d3b4d65fa574163cfa59394515d3c1cf16f4` | Apache-2.0 |
| fennel | fennel | github.com/alexmozaidze/tree-sitter-fennel | `3f0f6b24d599e92460b969aabc4f4c5a914d15a0` | CC0-1.0 |
| fish | fish | github.com/ram02z/tree-sitter-fish | `f435b0bd772578c70e5d158b85267bb886316f88` | Unlicense |
| gomod | gomod | github.com/camdencheek/tree-sitter-go-mod | `6efb59652d30e0e9cd5f3b3a669afd6f1a926d3c` | MIT |
| haskell | haskell | github.com/tree-sitter/tree-sitter-haskell | `0975ef72fc3c47b530309ca93937d7d143523628` | MIT |
| html | html | github.com/tree-sitter/tree-sitter-html | `73a3947324f6efddf9e17c0ea58d454843590cc0` | MIT |
| janet-simple | janet | github.com/sogaiu/tree-sitter-janet-simple | `3c1bdcfff374138da03a1db25c75efce623910fe` | CC0-1.0 |
| java | java | github.com/tree-sitter/tree-sitter-java | `e10607b45ff745f5f876bfa3e94fbcc6b44bdc11` | MIT |
| javascript | javascript | github.com/tree-sitter/tree-sitter-javascript | `58404d8cf191d69f2674a8fd507bd5776f46cb11` | MIT |
| jsdoc | jsdoc | github.com/tree-sitter/tree-sitter-jsdoc | `658d18dcdddb75c760363faa4963427a7c6b52db` | MIT |
| julia | julia | github.com/tree-sitter/tree-sitter-julia | `e0f9dcd180fdcfcfa8d79a3531e11d99e79321d3` | MIT |
| kotlin | kotlin | github.com/fwcd/tree-sitter-kotlin | `f66d2908542e93c0204c6c241f794afe4e9cd5d1` | MIT |
| latex | latex | github.com/latex-lsp/tree-sitter-latex | `8c75e93cd08ccb7ce1ccab22c1fbd6360e3bcea6` | MIT |
| make | make | github.com/alemuller/tree-sitter-make | `a4b9187417d6be349ee5fd4b6e77b4172c6827dd` | MIT |
| nix | nix | github.com/numtide/tree-sitter-nix | `70f34e95e30b7ebcc40815d4385d68576c4a15cd` | MIT |
| org | org | github.com/milisims/tree-sitter-org | `698bb1a34331e68f83fc24bdd1b6f97016bb30de` | MIT |
| perl | perl | github.com/tree-sitter-perl/tree-sitter-perl | `72a08a496a23212f23802490ef6f4700d68cfd0e` | Artistic-2.0 |
| proto | proto | github.com/sdoerner/tree-sitter-proto | `35a6a3b543e418b7037328261f40e912c767c598` | MIT |
| qmljs | qmljs | github.com/yuja/tree-sitter-qmljs | `0b2b25bcaa7d4925d5f0dda16f6a99c588a437f1` | MIT |
| query | query | github.com/tree-sitter-grammars/tree-sitter-query | `a6674e279b14958625d7a530cabe06119c7a1532` | Apache-2.0 |
| r | r | github.com/r-lib/tree-sitter-r | `0e6ef7741712c09dc3ee6e81c42e919820cc65ef` | MIT |
| ruby | ruby | github.com/tree-sitter/tree-sitter-ruby | `ad907a69da0c8a4f7a943a7fe012712208da6dee` | MIT |
| scala | scala | github.com/tree-sitter/tree-sitter-scala | `4d081d98670ff6e98ca42c085294fc75eec15e1d` | MIT |
| scheme | scheme | github.com/6cdh/tree-sitter-scheme | `c6cb7c7d7a04b3f5d999c28e2e9c0c31b2d50ece` | MIT |
| sql | sql | github.com/DerekStride/tree-sitter-sql | `851e9cb257ba7c66cc8c14214a31c44d2f1e954e` | MIT |
| swift | swift | github.com/alex-pinkus/tree-sitter-swift | `7b7909f2f6b9414be0958275f4c8e5d69c3bca43` | MIT |
| tsx | tsx, typescript | github.com/tree-sitter/tree-sitter-typescript | `75b3874edb2dc714fb1fd77a32013d0f8699989f` | MIT |
| typst | typst | github.com/uben0/tree-sitter-typst | `13863ddcbaa7b68ee6221cea2e3143415e64aea4` | MIT |
| verilog | verilog | github.com/tree-sitter/tree-sitter-verilog | `4457145e795b363f072463e697dfe2f6973c9a52` | MIT |
| vhdl | vhdl | github.com/jpt13653903/tree-sitter-vhdl | `b8e31d110c6b039899d0f307792bdb0ff50ece2c` | MIT |
| wgsl | wgsl | github.com/szebniok/tree-sitter-wgsl | `272e89ef2aeac74178edb9db4a83c1ffef80a463` | MIT |

## Test grammars (MIT; CC0-1.0; Apache-2.0)

The generated C of four packs' grammars at their pins, with the upstream licence file and a
`PROVENANCE.toml` (upstream, revision, licence, fetch command, SHA-256 of every file), from which the tests
make local `file://` repositories so the fetch and the build run without network: tree-sitter-elisp (MIT),
tree-sitter-commonlisp (MIT), tree-sitter-clojure (CC0-1.0) and tree-sitter-query (Apache-2.0).

- `tests/data/grammars/**`

## Lisp indentation tables recorded from GNU Emacs (GPL-3.0-or-later)

The `forms` of the Emacs Lisp, Common Lisp and Scheme packs' `indent.lua` are the indent methods of GNU
Emacs 32.0.50's symbols (`lisp-indent-function`, `common-lisp-indent-function` with its fallback,
`scheme-indent-function`), recorded as data by `tests/data/oracles/lisp-indent/tables.el` in `emacs -Q
--batch`; Emacs is GPL-3.0-or-later, as ned is. `crates/ned-lang/src/indent/lisp.rs` implements the behaviour
of `calculate-lisp-indent`, `lisp-indent-function`, `scheme-indent-function`, `common-lisp-indent-function`
(cl-indent.el) and clojure-mode's `clojure-indent-function` in ned's own code.

- `runtime/languages/elisp/indent.lua`
- `runtime/languages/commonlisp/indent.lua`
- `runtime/languages/scheme/indent.lua`

## clojure-mode's indentation table (GPL-3.0-or-later)

Source: https://github.com/clojure-emacs/clojure-mode, version 5.21.0, commit
f1cd680918d6e3c28247b54fb199e186ef9cfd9d, clojure-mode.el: the `define-clojure-indent` table. Copyright © 2007-2013
Jeffrey Chu, Lennart Staflin, Phil Hagelberg; Copyright © 2013-2026 Bozhidar Batsov, Artur Malabarba, Magnar
Sveen. Modified: written as a Lua table.

- `runtime/languages/clojure/indent.lua`

## fennel-mode's indentation table (GPL-3.0-or-later)

Source: https://git.sr.ht/~technomancy/fennel-mode, version 0.9.4, commit
2cf12616455d5b042cca8394f3ceb70b138e3043, fennel-mode.el: the `fennel-indent-function` properties. Copyright ©
2018-2025 Phil Hagelberg and contributors. Modified: written as a Lua table; `while` and `eval-compiler` changed,
and `when-let`, `if-let`, `macros` and `import-macros` added.

- `runtime/languages/fennel/indent.lua`

## janet-mode's indentation table (GPL-3.0-or-later)

Source: https://github.com/ALSchwalm/janet-mode, version 0.1.0, commit
9e3254a0249d720d5fa5603f1f8c3ed0612695af, janet-mode.el: the forms of `janet--set-indentation`. Copyright (c) 2019
Adam Schwalm. Modified: written as a Lua table; `if`, `if-let`, `if-not` and `try` changed, `and`, `or`, `cond`,
`reduce` and `varfn` left out, and more of Janet's forms added.

- `runtime/languages/janet/indent.lua`
