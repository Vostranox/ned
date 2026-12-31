-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- size: 160x54

-- The Markdown preview wraps headings and lays out styled blocks within the page margins.

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.modeline.path = "name" ]]
t.file("guide.md", [[
# Getting started with the program on a new machine

A short guide with **bold** words, `code` and a [link](other.md). Its paragraphs wrap at the window's
width or at a readable measure, whichever is narrower.

## Steps

1. Download the archive.
2. Unpack it.
3. Read the notes.
4. Run the installer.
5. Answer its questions.
6. Wait for it to finish.
7. Start the program.
8. Open a file.
9. Edit it.
10. Save it.

- A loose list keeps a blank line between its items.

- Like this one.

* [ ] An open task in a tight list
* [x] A done task

### Details

> A quoted remark that runs long enough to wrap onto a second line of the preview's page.

| Name | Age |
|:-----|----:|
| Ada  | 36  |

```rust
fn main() {
    println!("hello");
}
```

---

The end.
]])
t.file("other.md", "# Other\n")
t.open "guide.md"
t.settle()
t.keys "M-x markdown.preview RET"
t.settle()
