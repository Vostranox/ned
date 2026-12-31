-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- size: 100x40

-- In a narrow preview, wide tables stack into records and other blocks wrap within their margins.

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.modeline.path = "name" ]]
t.file("README.md", [[
# Features: what to check before version 2

- A list item long enough to wrap onto a second line of the narrow window's page.
  - A nested item that wraps as well, its lines hanging under its own text.

> A quoted remark that runs long enough to wrap onto a second line.

```rust
fn main() { println!("a code line longer than the narrow window is wide"); }
```

| ID | Item | Behaviour | Depends on | Uses | Priority | Review |
|----|------|-----------|------------|------|----------|--------|
| R12 | Prefix arguments | The key `C-u` runs `prefix.universal`, the digit keys and the minus key run `prefix.negative`; a command reads the value as a count or as a switch. | Each command says in its help text how it reads a count (see page 4). | `prefix.universal`, `prefix.digit`, `prefix.negative` | essential | ok (2026-05-06) |
| R14 | Named keyboard macros | `macro.name` (`C-x C-k n`) saves a macro in the file `macros.lua`. | `F3`, `F4` (`macro.end_or_call`), the counter and the key hints (`C-x C-k`). | `macro.name`, `config/lua/saved/macros.lua`, `examples/scenarios/macros/named.lua` | essential | ok (2026-05-06) |
| R10 | The list of agents | `agents.list` (`C-x a`). | A terminal or a shell; `C-x p t` opens one. | `agents.list` | **low** | |
| R16 | Line editing in shells | One command, one option, the `term-line` mode and its keys, with tests for each of them. | A terminal with its character mode, its copy mode and a shell. | `terminal.line_mode`, `terminal.line_keys`, `examples/terminal/src/line.rs`, `examples/scenarios/terminal/line.lua` | low (see the [note](notes.md)) | |
]])
t.file("notes.md", "# Notes\n")
t.open "README.md"
t.settle()
t.keys "M-x markdown.preview RET"
t.settle()
