<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# Languages

Open a source file. If ned chooses the wrong language, use `\[mode.set_major]` to pick the
buffer's major mode. Check `\[help.describe_syntax]` for the language and the state of its
syntax tree.

## Install a grammar

If a file needs a grammar that ned doesn't ship, ned asks before downloading and
building it. You need Git and a C compiler. Once built, the grammar works offline.
Keep typing to put the question off until you pause.

Decline or cancel to keep editing without syntax colours. ned remembers that choice
for the language. Run `\[language.install]` to install it later or retry a failed build.
Stop a build with `\[language.install_cancel]`.

To install missing grammars and their declared dependencies without asking, put
this in `init.lua`.

```lua
ned.opt.language.auto_install = true
```

## Set up a language server

Install the server where it will run. For an SSH project that means the remote host.
Enable `lsp.enable` to start installed servers when you open files.
Check `\[lsp.list]` if a server is missing.

To use a particular clangd for C++, put its path and flags in `init.lua`.

```lua
ned.opt.lsp.server_programs = {
  cpp = { "/opt/llvm/bin/clangd", "--header-insertion=never", "--completion-style=detailed" },
}
```

Save and run `\[settings.reload]`. Use `\[lsp.restart]` to apply the change to an automatically
started server. A server started with `\[lsp.start]` keeps its command line on restart.
A trusted project's server settings take precedence. See the `projects` guide.

- To insert arguments as fields when accepting a completion, enable `lsp.snippets`.
- For inferred types and parameter names, enable `lsp.inlay_hints`.
  The server must supply the hints.
- For inline errors, hints, code lenses and dimmed inactive branches together,
  copy `examples/settings/full-ide.lua` into `init.lua`.

## Check a change before renaming a symbol

1. Put the cursor on the name. Use `\[lsp.hover]` to read its documentation
   and `\[symbol.definition]` to visit its definition.
2. Use `\[symbol.references]` to check where the name occurs. The `symbols` guide
   shows how to include files you haven't opened.
3. At the name, use `\[lsp.rename]` to change it everywhere the server finds it.
   Review the edits before saving.

For a warning or error, put the cursor on the flagged code.
Use `\[help.at_point]` to read the message and `\[lsp.code_actions]` to check for a fix
the server can apply.

## Format code

Run `\[format.buffer]` for the file or `\[format.region]` for a selection.
By default ned prefers a formatter such as clang-format or rustfmt.
Set `format.with` to `"server"` to prefer the language server.

For automatic formatting in buffers with a server, enable `lsp.format_on_save`.
See `examples/settings/formatting.lua` for a per-language choice.

## Preview Markdown

Run `\[markdown.preview]` to open a preview beside your file. Edit the source and the preview
follows. Run the command again to close it. Adjust the line width with `markdown.preview_width`.

## Add a language pack

Use `\[language.new]` with a tree-sitter grammar's repository URL or a local checkout.
Answer the questions about missing settings. Review the generated `language.toml` while
ned builds the grammar.

1. Check the file patterns and mode name. Open a matching file to try them.
2. If the grammar has no highlighting rules, edit `queries/highlights.scm` in the pack.
   The `themes` guide shows how to colour a capture.
3. If ned set `language.packs_dir` for this session, put the directory it reports in `init.lua`
   so ned finds the pack next time.

For a simple file type, you can start without a grammar. Set `language.packs_dir` to a directory of your own in `init.lua`.
Save this as `applog/language.toml` under that directory and restart ned.

```toml
# language.toml
display_name = "Application log"
files = ["*.applog"]

[mode]
name = "applog"
parent = "text"
```

Use `\[help.search]` to find `language.grammar_sources` for overriding a grammar.
