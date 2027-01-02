<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# The symbol index

Use `\[symbol.pick_project]` to find a definition in the current project and major mode.
Search by name or by the enclosing name. For example, `Shape` also finds its method `area`.

With the cursor on a name, use `\[symbol.definition]` to go to its definition or
`\[symbol.references]` to find uses. The index can supply results when the language server
has no answer.

Use `\[jump.back]` to return to the call site, even after scrolling, searching or switching
buffers. Repeat to retrace earlier lookups. Use `\[jump.forward]` to go forward again.
These keys also work for files opened at point.

These lookup shortcuts skip other jumps. To include paragraph moves and visits
from a Git file list, run `jump.back` or `jump.forward` by name.

## Choose what counts as a jump

Use `\[help.describe_key]` to find a movement command. Add its name to
`jump.commands` in `init.lua` to record successful moves. In your own command,
you can call `ned.jump.push()` just before moving instead.

```lua
ned.opt.append("jump.commands", "move.line_end")

ned.command.define("user.first_todo", {
  doc = "Jump to the first TODO in the buffer.",
  run = function(cx)
    local at = cx.buffer:text():find("TODO", 1, true)
    if not at then return end
    for _, cursor in ipairs(cx.view:selections()) do
      if cursor.primary and cursor.head == at - 1 then return end
    end
    ned.jump.push()
    cx.view:set_selections({ at - 1 })
  end,
})
```

## Include unopened files

The index starts with open buffers. Run `\[index.git_files]` to include the
whole project. In a Git repository, this includes tracked files and untracked
files that Git doesn't ignore.

To index part of the project, replace its file list in one of these ways.

- Use `\[index.files]` and enter a shell command that prints one path per line.
  For example, `fd -e rs -E target` lists Rust source files outside the build directory.
- Narrow `\[file.find_project]` to the files you want. Use `\<prompt>\[act.at_point]`
  and then `\<actions:file>\[prompt.index_files]`.
- In a directory listing, mark files and run `\[dir.index_marked]`.
  See the `dir` guide to select by name or contents.

In Lua, give `ned.index.files` a command or a list of paths relative to the
project root. This command indexes two Rust files.

```lua
ned.command.define("user.index_parser", {
  doc = "Index the lexer and parser in this project.",
  run = function()
    ned.index.files { paths = { "src/lexer.rs", "src/parser.rs" } }
  end,
})
```

## Update the index

ned watches indexed files in the project. New source files can trigger
your file command again, so choose one that's safe to repeat. Explicit
paths stay fixed until you replace them.

Use `\[index.reload]` to refresh the index manually, including files outside
the project.

Use `\[index.forget]` to remove the project's index and its saved copy.
Indexing skips missing grammars. Install one with `\[language.install]`, then run `\[index.reload]`.

## Give a slow server more time

Use `\[keyboard.quit_dwim]` to cancel a request. With an active selection,
press it once to clear the selection and again to cancel. To increase the
default timeout from three seconds to five, put this in `init.lua`.

```lua
ned.opt.lsp.request_timeout_ms = 5000
```

This timeout doesn't apply to commands that code actions and code lenses
run on the server.

Check `\[lsp.list]` if results are missing. See the `languages` guide to configure or restart
a language server.
