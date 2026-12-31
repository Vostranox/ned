-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- size: 140x40

-- Variable-pitch prose wraps by glyph width in the Markdown preview.

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.modeline.path = "name" ]]
t.file("guide.md", [[
# Proportional text in the preview

A paragraph of prose with **bold** and *italic* words, a `code span` that keeps the grid, and a
[link](other.md). Narrow letters such as i and l take less room than wide ones such as m and W, so a
line holds more words than the same measure of monospace cells.

## A list and a quote

- An item that runs long enough to wrap onto a second line under its own text, as prose does.
- A short one.

> A quoted remark in prose, its bar on the grid.

| Name | Age |
|:-----|----:|
| Ada  | 36  |

```rust
fn main() { println!("code stays on the grid"); }
```
]])
t.file("other.md", "# Other\n")
t.open "guide.md"
t.settle()
t.keys "M-x markdown.preview RET"
t.settle()
