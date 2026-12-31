<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# Credits

ned is free software under the GNU General Public License, version 3 or later; Copyright (C) 2026
Vostranox. It owes its design to the projects below, and it contains code and data from some of them.

A release carries `LICENSE`, the licence texts in `LICENSES/`, this file as `CREDITS.md`, the notices of
the code ned contains in `THIRD_PARTY.md` and the licence files of every linked crate in
`THIRD_PARTY-LICENSES.md`.

## The design

ned's design follows these projects. The code and data it took from some of them are listed in the next
section.

- GNU Emacs: the model of the whole: buffers, windows, modes, keymaps, commands by name, the minibuffer,
  and how most editing, search, directory and help commands behave.
- magit and transient: the git status buffer, its sections and keys, logs, rebases, menus and argument completion.
- consult: searches with live previews, ripgrep and fd prompts, the buffer switcher's groups.
- vertico: the vertical list of a prompt's candidates.
- orderless: matching by words in any order.
- marginalia: the notes beside a prompt's candidates.
- embark: acting on the thing at point, exporting a prompt's candidates to a buffer.
- dirvish: directory listings with previews and a tree.
- wgrep: editing search results in place.
- multiple-cursors: several cursors and their commands.
- visual-regexp: replacing with a regexp while the matches show.
- string-inflection: cycling a name between its cases.
- treesit-auto: a language's grammar set up when its first file opens.
- corfu and cape: the completion popup in the buffer and its sources.
- diff-hl: the git gutter.
- meow: the modal states and their keys.
- perspective: spaces.
- prescient: sorting candidates by recent and frequent use.
- popper: the bottom slot for popups.
- yasnippet: snippets and their fields.
- kind-icon: the kind's tag before a completion.
- rainbow-mode: colours shown in the text they name.
- sudo-edit: editing a file as another user.
- avy: jumping to a label.
- vundo: the undo tree view.
- which-key: the key hints.
- Eglot and Flycheck: the language server client and the checkers.
- with-editor: git's editor and passwords asked in the running ned.
- zoxide: jumping to the directories used most.
- eza: the directory listing's columns: modes, readable sizes, owners and dates, directories first.
- Zed: the GPU-drawn interface, the git panel, the git graph, the agent panel, popups and cards, the
  project panel and the outlines of its icons (Lucide's).
- Helix: text objects and match mode.
- herdr: finding the agents in terminals, the keys and wheel of legacy programs, reading processes.
- Ghostty: the terminal.
- VS Code: the Markdown preview beside its file, the encoding's actions.
- The Language Server Protocol: how ned talks to language servers.

## Code and data ned contains

Each file taken from another project keeps its licence and names its source. `THIRD_PARTY.md` lists them
with their revisions.

- herdr (Apache-2.0): the terminal's binding to libghostty-vt, the PTY actor, the environment's scrub, the
  terminal manager and the agent manifests and detection.
- Ghostty (MIT): libghostty-vt, the terminal emulator, with the Zig packages of its build.
- Lua (MIT), by Lua.org, PUC-Rio: the language of ned's configuration and plugins, compiled in.
- PCRE2 (BSD-3-Clause WITH PCRE2-exception), by Philip Hazel, and sljit (BSD-2-Clause), by Zoltan Herczeg: the look-around
  patterns of file search, compiled in.
- simdutf (Apache-2.0 OR MIT): decoding UTF-8 and base64 in libghostty-vt; its CPU detection comes from
  PyTorch (BSD-3-Clause).
- Zed (Apache-2.0): gpui's shaders for rounded cards, shadows and the contrast of text.
- Zed (GPL-3.0-or-later): the completion menu's labels and the inline diff hunks, reimplemented; the git
  graph, panel and commit view and the project panel, measured; the Markdown text objects.
- Windows Terminal (MIT): the gamma correction of text, as Zed adapted it.
- Helix (MPL-2.0): the tree-sitter queries of most languages, the grammar pins of the language packs,
  and its port of the Gruber Darker theme. The D highlight query includes Garrett D’Amore’s MIT work.
- tree-sitter-jai (MIT-0), by constantitus: the Jai grammar and the basis of its highlighting query.
- nvim-treesitter (Apache-2.0): queries and folds of some languages.
- The tree-sitter grammars (MIT, CC0-1.0, Apache-2.0, WTFPL) provide the generated parsers of the
  built-in languages. By default ned asks before fetching a pack's grammar from its project.
- GNU Emacs (GPL-3.0-or-later): the syntax, script and character folding tables, the syntax scanners,
  the rectangle functions, the compilation and grep message patterns, man's patterns, the compression
  formats, the indentation rules of C, CMake, Go, JSON, Lua, Rust and TOML, and the Lisp indentation
  tables.
- zig-ts-mode, clojure-mode, fennel-mode and janet-mode (GPL-3.0-or-later): the indentation of Zig, Clojure,
  Fennel and Janet.
- rust-mode (MIT OR Apache-2.0) and go-mode (BSD-3-Clause): their patterns for Rust's and Go's messages.
- magit, avy and vundo (GPL-3.0-or-later): building patches for staging, the tree of jump labels and the
  undo tree's drawing.
- cape (GPL-3.0-or-later): the keywords the completion offers per language.
- gnulib (GPL-3.0-or-later): the version sort of file names.
- Nerd Fonts (MIT): the symbol font built into ned, with the icons of Codicons and Font Awesome (CC-BY-4.0),
  Material Design Icons (Apache-2.0), Pomicons and Weather Icons (OFL-1.1), Font Logos (Unlicense),
  Devicons, Octicons, Seti-UI, the Powerline symbols and others (MIT), and glyphs from Hack (MIT AND
  Bitstream-Vera). The tests draw with JetBrains Mono, Noto Sans Hebrew, Noto Color Emoji, Cantarell and BIZ
  UDGothic (OFL-1.1).
- Themes (MIT): the colours of Solarized, Dracula, gruvbox, Nord, Catppuccin, Tokyo Night, Atom One Dark,
  GitHub's themes and gruber-material-dark; the Modus themes (GPL-3.0-or-later).
- raw-window-metal (MIT OR Apache-2.0), with drawable tracking for Metal presentation times.
- smithay-clipboard (MIT), patched for one clipboard per load, and the Rust crates ned links, each under
  its own licence.
