# Editor features and reference data

Files that use code from another project name the source in their comments. When the licence differs
from ned's, the file header includes it too, as in the rust-mode and go-mode rules below.

## GNU Emacs, data recorded from it (GPL-3.0-or-later)

Source: GNU Emacs 32.0.50, https://git.savannah.gnu.org/cgit/emacs.git, master (the local build reports
commit 70ac2c7d8ffb30999e974a189558161efd738539; the dumps record no revision). Unmodified data, dumped in
`emacs -Q --batch`: the standard syntax table above ASCII and `char-script-table`
(`tests/vectors/lang/emacs/dump-unicode.el`, generated into Rust by `cargo xtask vectors --write`) and
`char-fold-table` (`tests/data/oracles/regex/charfold/dump-charfold.el`). They come from these files:

- src/syntax.c: Copyright (C) 1985, 1987, 1993-1995, 1997-1999, 2001-2026 Free Software Foundation, Inc.
- lisp/international/characters.el: Copyright (C) 1997, 2000-2026 Free Software Foundation, Inc.; Copyright
  (C) 1995-2011 National Institute of Advanced Industrial Science and Technology (AIST), Registration Number
  H14PRO021; Copyright (C) 2003 the same institute, Registration Number H13PRO009
- lisp/char-fold.el: Copyright (C) 2015-2026 Free Software Foundation, Inc.

ned's files with this data:

- `crates/ned-lang/src/syntax/unicode.rs`
- `tests/vectors/lang/data/unicode-syntax.json`
- `tests/vectors/lang/data/unicode-script.json`
- `crates/ned-search/src/regex/charfold.txt`
- `tests/data/oracles/regex/charfold/table.txt`

## GNU Emacs Lisp and C ported to ned (GPL-3.0-or-later)

Source: GNU Emacs 32.0.50, as above: lisp/rect.el and `move-to-column` in src/indent.c (the rectangle
functions' line edits, replayed against Emacs' answers in `tests/scenarios/rect/oracle/`). Modified:
rewritten in Rust over ned's text and display columns.

- `crates/ned-core/src/select/rect.rs`

The same release's src/syntax.c (the scanners, stepped one character at a time as Emacs steps them),
lisp/font-lock.el (`font-lock-fontify-syntactically-region`) and src/keymap.c (`access_keymap_1`, the
lookup a test's model of keymaps transcribes): rewritten in Rust over ned's text and keymaps.

- `crates/ned-lang/src/syntax/mod.rs`
- `crates/ned-lang/src/syntax/ppss.rs`
- `crates/ned-core/tests/keymap_model.rs`

The Python engines reimplement the behaviour of lisp/progmodes/python.el in Rust. The syntax module
follows its statement and block motion and `python-info-*` predicates. The indenter uses that context
to indent lines and regions.

- `crates/ned-lang/src/syntax/python.rs`
- `crates/ned-lang/src/indent/python.rs`

The C-family indentation presets follow lisp/progmodes/c-ts-mode.el and lisp/progmodes/c-ts-common.el.
Their rules, matchers, anchors and offsets are rewritten in Rust for ned's rule tables.

- `crates/ned-lang/src/indent/presets.rs`

Two Rust modules follow lisp/treesit.el. Navigation finds the current, previous and next thing and
implements `treesit-navigate-thing`. The indentation engine applies `treesit-simple-indent` rules
from Lua tables.

- `crates/ned-lang/src/thing/nav.rs`
- `crates/ned-lang/src/indent/rules.rs`

The word boundary test reimplements `word_boundary_p` from src/category.c in Rust with the default
rules for combining and separating characters by script and category.

- `crates/ned-lang/src/syntax/standard.rs`

The same release's lisp/progmodes/compile.el (`compilation-error-regexp-alist-alist`) and
lisp/progmodes/grep.el (`grep-regexp-alist`): about 75 rules, their regexps translated to Rust syntax and
checked against Emacs (250 of 252 recorded messages equal).

- `crates/ned-search/src/locus/builtin.rs`

The same release's lisp/man.el (`Man-heading-regexp`, `Man-reference-regexp`, `Man-see-also-regexp`)
and, from Emacs 31.1, lisp/dired-aux.el (`dired-compress-file-suffixes`, `dired-compress-file-alist`):
the patterns and the tables of formats, written as Rust regexes and tables.

- `crates/ned-code/src/man.rs`
- `crates/ned-dir/src/compress.rs`

The files this section names are each Copyright (C) Free Software Foundation, Inc., for these years:

- src/category.c: 1998, 2001-2026; also Copyright (C) 1995-2011 National Institute of Advanced Industrial
  Science and Technology (AIST), Registration Number H14PRO021, and Copyright (C) 2003 the same institute,
  Registration Number H13PRO009
- src/indent.c: 1985-1988, 1993-1995, 1998, 2000-2026
- src/keymap.c: 1985-1988, 1993-1995, 1998-2026
- src/syntax.c: 1985, 1987, 1993-1995, 1997-1999, 2001-2026
- lisp/dired-aux.el: 1985-2026
- lisp/font-lock.el: 1992-2026
- lisp/man.el: 1993-2026
- lisp/rect.el: 1985, 1999-2026
- lisp/treesit.el: 2021-2026
- lisp/progmodes/c-ts-common.el: 2023-2026
- lisp/progmodes/c-ts-mode.el: 2022-2026
- lisp/progmodes/compile.el and grep.el: 1985-1987, 1993-1999, 2001-2026
- lisp/progmodes/python.el: 2003-2026

## rust-mode's compilation rules (MIT OR Apache-2.0)

Source: https://github.com/rust-lang/rust-mode, the user's package `rust-mode-20260725.1442` (MELPA),
commit 0058837c048cc031ca1a13f598a6a6604777458b, rust-compile.el (`rustc-colon-compilation-regexps`,
`rustc-backtrace-compilation-regexps`, `rustc-refs-compilation-regexps`; author Mozilla, "distributed under
the terms of both the MIT license and the Apache License (version 2.0)"). Modified: the three regexps
translated to Rust syntax as locus rules.

- `crates/ned-search/src/locus/builtin.rs`

## go-mode's go-test rule (BSD-3-Clause)

Source: https://github.com/dominikh/go-mode.el, the user's package `go-mode-20260510.1707` (MELPA), commit
8aaaa9d2574d7862ecbbe1ff369e88fe3796c8be, go-mode.el (`go-test` in `compilation-error-regexp-alist-alist`;
Copyright 2013 The go-mode Authors. All rights reserved; "Use of this source code is governed by a
BSD-style license"). Modified: the regexp translated to Rust syntax as a locus rule.

- `crates/ned-search/src/locus/builtin.rs`

## herdr's rules, followed and written anew

Source: https://github.com/herdrdev/herdr, commit dec3156a6f795450d1b1b634f0a0d5cefd056ee3: the exception
table for programs that negotiated no keyboard protocol (`legacy_shell_key`, `legacy_super_chord` in
src/pane/input.rs), the wheel's routing (`wheel_routing`) and the PageUp/PageDown rule, and the process
inspection of src/platform/linux.rs, macos.rs and windows.rs. Read against that commit on 2026-11-23: the
rules are followed and the code is written anew over ned's types (no code copied), as in agent detection.

- `crates/ned-vt/src/effects/mod.rs`
- `crates/ned-vt/src/keys.rs`
- `crates/ned-vt/src/mouse.rs`
- `crates/ned-platform/src/proc/inspect_linux.rs`
- `crates/ned-platform/src/proc/inspect_macos.rs`
- `crates/ned-platform/src/proc/inspect_windows.rs`

## cape's keyword lists (GPL-3.0-or-later)

Source: https://github.com/minad/cape, the user's package `cape-20260927.2347` (MELPA), `cape-keyword.el`
(Copyright (C) 2021-2026 Free Software Foundation, Inc.). Used: `cape-keyword-list`'s keywords of the
languages ned ships, sorted.

- `crates/ned-complete/src/inbuffer/providers.rs`

## GNU Emacs's tree-sitter indentation rules (GPL-3.0-or-later)

Source: GNU Emacs 32.0.50, as above. Modified: each mode's rules written as ned's indentation table in Lua,
the patterns as Rust regexes. In lisp/progmodes: c-ts-mode.el, cmake-ts-mode.el, go-ts-mode.el,
json-ts-mode.el and rust-ts-mode.el, Copyright (C) 2022-2026 Free Software Foundation, Inc.; and
lua-ts-mode.el, Copyright (C) 2023-2026 Free Software Foundation, Inc. In lisp/textmodes: toml-ts-mode.el,
Copyright (C) 2022-2026 Free Software Foundation, Inc. The HLSL and Slang tables follow the Emacs
modes of ned's author, which adapt parts of c-ts-mode.el.

- `runtime/indent/c.lua`
- `runtime/indent/cmake.lua`
- `runtime/indent/go.lua`
- `runtime/indent/hlsl.lua`
- `runtime/indent/json.lua`
- `runtime/indent/lua.lua`
- `runtime/indent/rust.lua`
- `runtime/indent/slang.lua`
- `runtime/indent/toml.lua`

## zig-ts-mode (GPL-3.0-or-later)

Source: https://codeberg.org/meow_king/zig-ts-mode, commit 004cb409c129f28ce4cf73f0080782f08d1dc724,
zig-ts-mode.el: `zig-ts--indent-rules`. Copyright (C) 2023-2026 meowking. Modified: the rules written as ned's
indentation table in Lua, the patterns as Rust regexes.

- `runtime/indent/zig.lua`

## magit (GPL-3.0-or-later)

Source: https://github.com/magit/magit, the user's package `magit-20261005.508` (MELPA), lisp/magit-apply.el
(`magit-apply-diff`, `magit-apply-hunk`, `magit-apply-hunks`, `magit-diff-hunk-region-patch`,
`magit-apply--adjust-hunk-new-starts`), Copyright (C) 2008-2026 The Magit Project Contributors; and
`diff-fixup-modifs` of Emacs' `diff-mode.el`, Copyright (C) 1998-2026 Free Software Foundation, Inc.
Modified: the patch construction ported literally to Rust.

- `crates/ned-git/src/patch.rs`

## avy (GPL-3.0-or-later)

Source: https://github.com/abo-abo/avy, the user's package `avy-20241101.1357` (MELPA): `avy-tree` and
`avy-subdiv`, the balanced tree of labels. Copyright (C) 2015-2020 Free Software Foundation, Inc.
Modified: the behaviour reimplemented in Rust for ned's labels, not copied.

- `crates/ned-edit/src/labels.rs`

## vundo (GPL-3.0-or-later)

Source: https://github.com/casouri/vundo, version 2.4.0 (GNU ELPA): `vundo--draw-tree` and the commands
that walk the tree. Copyright (C) 2019-2023 Free Software Foundation, Inc. Modified: the
drawing and the walk reimplemented in Rust over ned's undo tree, checked against vundo's own drawings recorded in
`emacs -Q --batch`.

- `crates/ned-edit/src/undo_view.rs`

## Zed's git graph, git panel, commit view and lists, measured (GPL-3.0-or-later)

Source: https://github.com/zed-industries/zed, commit 784e431c42c5c6ef2f10da9b20503a5e8f506df9 (Copyright
2022-2026 Zed Industries, Inc.): crates/git_ui/src/git_graph.rs (lane width, line width, the commit ring),
`git_panel.rs`, `commit_view.rs`, the project diff and buffer header, the tab switcher and `ListSubHeader`.
Modified: sizes and proportions measured and the looks reimplemented for ned's buffers, not copied.

- `crates/ned-render/src/sprite/commit_graph.rs`
- `crates/ned-render/src/sprite/graph.rs`
- `crates/ned-render/src/sprite/shapes.rs`
- `crates/ned-git-ui/src/log_look.rs`
- `crates/ned-git-ui/src/status_look.rs`
- `crates/ned-git-ui/src/revision_look.rs`
- `crates/ned-git-ui/src/diff_look.rs`
- `crates/ned-core/src/list/table.rs`

## Zed's Markdown text objects (GPL-3.0-or-later)

Source: https://github.com/zed-industries/zed, commit 784e431c42c5c6ef2f10da9b20503a5e8f506df9,
crates/languages/src/markdown/textobjects.scm: a section, its heading and what follows up to the next
heading of its level. Modified: written with helix's capture names (`@class.around`, `@class.inside`).

- `runtime/queries/ned/markdown/textobjects.scm`
