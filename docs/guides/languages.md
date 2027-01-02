<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# Languages

If ned chooses the wrong language, use `\[mode.set_major]` to change the
buffer's major mode. Check `\[help.describe_syntax]` for the language and the
state of its syntax tree.

## Install a grammar

Bundled grammars work without a compiler. For a missing grammar, ned waits for
a pause in typing before asking to download and build it. You need Git and a
C compiler. Some grammars also need a C++ compiler for their scanner.
Set `language.cc_program` and `language.cxx_program` to choose the compilers.
Once built, the grammar works offline.

Decline or cancel to keep editing without syntax colours. ned remembers that choice
for the language. Run `\[language.install]` to install it later or retry a failed build.
Stop a build with `\[language.install_cancel]`.

To install missing grammars and their dependencies automatically, put this in
`init.lua`. Grammar sources supplied by packages still need your approval.

```lua
ned.opt.language.auto_install = true
```

## Set up a language server

Install the server where it will run. For an SSH project that means the remote host.
Use `\[lsp.start]` to start the server for the current buffer or `\[lsp.list]`
to see which servers are running or missing.

To start installed servers as you open files, put `ned.opt.lsp.enable = true`
in `init.lua`. To use a particular clangd for C++, add its path and flags too.

```lua
-- Configure clangd for C++
ned.opt.lsp.server_programs = {
  cpp = { "/opt/llvm/bin/clangd", "--header-insertion=never", "--completion-style=detailed" },
}
```

Save and run `\[settings.reload]`, then `\[lsp.restart]`. Manually started
servers keep their command line on restart. Trusted project settings
take precedence. See the `projects` guide.

- To insert arguments as fields when accepting a completion, enable `lsp.snippets`.
  If the server is already running, use `\[lsp.restart]` so it knows to send snippets.
- For inferred types and parameter names, enable `lsp.inlay_hints`.
  The server must supply the hints.
- For inline errors, hints, code lenses and dimmed inactive branches together,
  copy `examples/settings/full-ide.lua` into `init.lua`.

## Complete at several cursors

Use `\[complete.at_point]` to see suggestions for the primary cursor.
Choosing `HashMap` completes both `Ha` and `Hash` and leaves `Set` alone.
Cursors with the same input as the primary cursor also share fuzzy matches.
If replacements overlap, the primary cursor takes precedence.

- In the popup, use `\<completion-popup>\[completion.expand]` to extend a shared
  prefix or `\<completion-popup>\[completion.insert_separator]` to add a filter word.
  Use `\<completion-popup>\[completion.accept]` to accept the current candidate.
  This clears the extra filter text at every cursor. `completion.keys` controls
  when Tab and Return accept a candidate.
- With `completion.auto` set to `"inline"` or `"inline_unique"`, the suggestion
  appears at the primary cursor. Use `\<completion-inline>\[completion.inline_accept]`
  to accept it at all matching prefixes.
- Unmatched cursors stay active. Typing in a snippet field also inserts text
  there. See the `lines` guide for moving between fields.

Each cursor keeps its own indentation for multiline suggestions unless the
server requests verbatim text. A shared import is inserted once. ned reuses
matching word endings. Choosing `counter` between `co` and `ter` fills in `un`.

When a server replaces more than a prefix, the whole range must match at
each cursor, including the prefix. A completion that rewrites `items.fo` skips
`other.items.fo`. If the server hasn't supplied the edit for the expression
before `.` or `::` yet, ned completes only at the primary cursor.

## Check a change before renaming a symbol

1. Put the cursor on the name. Use `\[lsp.hover]` to read its documentation
   and `\[symbol.definition]` to visit its definition.
2. Use `\[symbol.references]` to check where the name occurs. The `symbols` guide
   shows how to include files you haven't opened.
3. At the name, use `\[lsp.rename]`. If the server needs to open other files
   or perform file operations, review the proposed changes before accepting.
   Check the edited buffers before saving.

For a warning or error, put the cursor on the flagged code.
Use `\[help.at_point]` to read the message and `\[lsp.code_actions]` to check for a fix
the server can apply.

## Format code

Use `\[format.buffer]` for the whole buffer or `\[format.region]` for selected
lines. **Without a selection, both commands format the whole buffer.**
Project commands and rustfmt always format the whole buffer.

`format.region` includes all active selections. Selections on the same line
form one range. A selection ending at the start of a line leaves that line out.

- If clang-format changes an unselected line, ned applies no edits.
- If a language server changes more than indentation outside the selected
  lines, ned keeps only indentation changes inside them. To apply a change
  that moves code between lines, select all the affected lines and try again.

You can keep typing while the formatter runs. If your edits overlap the
formatter's changes, ned keeps your edits and skips the formatting result.
Run the command again to format the updated text.

By default ned prefers a trusted project formatter or the language's formatter.
Set `format.with` to `"server"` to try the server first.
See `examples/settings/formatting.lua` for a per-language choice.

Enable `lsp.format_on_save` for buffers attached to a server. A formatting
failure still allows the save.

## Preview Markdown

Use `\[markdown.preview]` to show or hide a live preview beside your file.
Adjust the line width with `markdown.preview_width`.

## Add a language pack

Use `\[language.new]` with a tree-sitter grammar's repository URL or a local checkout.
Answer the questions about missing settings. Review the generated `language.toml` while
ned builds the grammar.

1. Check the file patterns and mode name. Open a matching file to try them.
2. If the grammar has no highlighting rules, edit `queries/highlights.scm` in the pack.
   The `themes` guide shows how to colour a capture.
3. If ned set `language.packs_dir` for this session, put the directory it reports in `init.lua`
   so ned finds the pack next time.

For a simple file type, you can start without a grammar. In `init.lua`, set
`language.packs_dir` to a directory of your own. Save this as
`applog/language.toml` under that directory and restart ned.

```toml
# language.toml
display_name = "Application log"
files = ["*.applog"]

[mode]
name = "applog"
parent = "text"
```

Use `\[help.search]` to find `language.grammar_sources` for overriding a grammar.
