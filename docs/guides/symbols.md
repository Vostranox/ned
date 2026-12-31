<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# The symbol index

Use `\[symbol.pick_project]` to find a definition in the current project and major mode.
Type its name or the name that encloses it. For example, search for `Shape` to find its method
`area`.

With the cursor on a name, use `\[symbol.definition]` to go to its definition or
`\[symbol.references]` to find uses. The index can supply results when the language server
has no answer.

Use `\[jump.back]` to return to the call site, even after scrolling, searching or switching
buffers. Repeat to retrace earlier lookups. Use `\[jump.forward]` to go forward again.
These keys also work for files opened at point.

The keys pass `args = { "lookup" }`. Run `jump.back` or `jump.forward` by name to include
other jumps, such as paragraph moves and visits from a Git file list.

## Choose what counts as a jump

Use `\[help.describe_key]` to find the command your scheme runs, then append its name to
`jump.commands` in `init.lua`. Only a successful move counts, even when the command waits
for input. In your own command, you can call `ned.jump.push()` just before the move instead.

```lua
ned.opt.append("jump.commands", "move.line_end")

ned.command.define("user.first_todo", {
  doc = "Jump to the first TODO in the buffer.",
  run = function(cx)
    local at = cx.buffer:text():find("TODO", 1, true)
    if at and at - 1 ~= cx.view:selections()[1].head then
      ned.jump.push()
      cx.view:set_selections({ at - 1 })
    end
  end,
})
```

## Include unopened files

The index starts with open buffers. Run `\[index.git_files]` to include the project.
In a Git repository this uses Git's file list.

To index just part of a large tree, use one of these methods.
Each replaces the project's previous set of indexed files.

- Use `\[index.files]` and enter a shell command that prints one path per line.
  For example, `fd -e rs -E target` lists Rust source files outside the build directory.
- Narrow `\[file.find_project]` to the files you want. Use `\<prompt>\[act.at_point]`
  and then `\<actions:file>\[prompt.index_files]`.
- In a directory listing, mark files and run `\[dir.index_marked]`.
  See the `dir` guide to select by name or contents.

To repeat a custom search from a Lua command, use `ned.index.files` in its `run` function.
Give it a command or a list of paths relative to the project root.
For example, this selects two Rust files.

```lua
ned.command.define("user.index_parser", {
  doc = "Index the lexer and parser in this project.",
  run = function()
    ned.index.files { paths = { "src/lexer.rs", "src/parser.rs" } }
  end,
})
```

## Update the index

ned watches indexed files in the project. Run your custom file command again to include
new files. For files outside the project, run `\[index.reload]` to pick up changes.

Use `\[index.forget]` to remove the project's index and its saved copy.
Indexing skips missing grammars. Install one with `\[language.install]`, then run `\[index.reload]`.

## Give a slow server more time

Use `\[keyboard.quit_dwim]` to cancel a request. If requests often time out while
the language server indexes the project, allow five seconds in `init.lua`.

```lua
ned.opt.lsp.request_timeout_ms = 5000
```

Commands that code actions and code lenses run on the server have no time limit.

Check `\[lsp.list]` if results are missing. See the `languages` guide to configure or restart
a language server.
