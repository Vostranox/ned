-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- The Markdown preview renders styled text and decorations within the configured width.

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.modeline.path = "name" ]]

t.file("README.md", [[
# Preview *demo*

Some **bold** text, `code` and a [link](other.md).

## Table

| Name | Age |
|:-----|----:|
| Ada  | 36  |

```rust
fn main() {}
```

- one
- [ ] two
- [x] three

3. third
4. fourth

> quoted words

---

The end.
]])
t.file("other.md", "# Other\n")
t.open "README.md"
t.settle()
t.keys "M-x markdown.preview RET"
t.settle()

local preview = "README.md preview"
t.eq(t.lua "return ned.buffer.current().name", "README.md", "the source's window stays selected")
t.eq(t.buffer(preview), [[

  Preview demo

  Some bold text, code and a link.

  Table

  ╭──────┬─────╮
  │ Name │ Age │
  ├──────┼─────┤
  │ Ada  │  36 │
  ╰──────┴─────╯


    fn main() {}


    • one
    ☐ two
    ☑ three

   3. third
   4. fourth

  ▎ quoted words


  The end.
]], "the preview's text: the markup left out")
t.eq(t.lua(("local b = ned.buffer.get(%q) return b.visibility .. ' ' .. tostring(b.read_only) .. ' ' .. b.mode")
  :format(preview)), "hidden true markdown-preview", "a hidden, read-only buffer of its mode")

local decorations = t.lua(([[
  local b = ned.buffer.get(%q)
  local out = {}
  for _, d in ipairs(ned.decor.namespace("markdown.preview"):get(b)) do
    out[#out + 1] = d.kind .. " " .. (d.face or "-") .. " " .. (d.text or "-") .. " [" .. b:text(d.from, d.to) .. "]"
  end
  return table.concat(out, "\n")
]]):format(preview))
local function has(line, what)
  t.ok(decorations:find(line, 1, true), (what or line) .. ":\n" .. decorations)
end
has("sized markdown-preview-heading-1 - [Preview demo]", "the first heading, sized")
has("sized markdown-preview-heading-2 - [Table]", "the second heading, sized")
has("virtual_lines - ─────", "a rule under a heading and the thematic break")
has("highlight markdown-preview-italic - [demo]", "emphasis")
has("highlight markdown-preview-bold - [bold]", "strong emphasis")
has("highlight markdown-preview-code - [code]", "a code span")
has("highlight markdown-preview-link - [link]", "a link in the link face")
has("button - markdown.open_link [link]", "a link's button")
has("line_face markdown-preview-code-block - []", "the fence's band")
has("eol - rust []", "the fence's language")
has("highlight markdown-preview-table-header - [Name]", "the table's header")
has("highlight markdown-preview-quote-bar - [▎]", "the quote's bar")
has("highlight markdown-preview-task-done - [☑]", "a done task's box")
t.ok(decorations:match("highlight [%w%-%.]+ %- %[fn%]"), "the fence's code in Rust's colours:\n" .. decorations)

local function heading(level)
  local face = t.lua(("return ned.face.get('markdown-preview-heading-%d')"):format(level))
  return face.size .. " " .. face.weight
end
t.eq(heading(1), "200 700", "the first level twice as large, bold")
t.eq(heading(2), "150 700", "the second half as large again, bold")

t.lua [[ ned.opt.markdown.preview_width = 20 ]]
t.settle()
t.ok(t.buffer(preview):find("\n  Some bold text, code\n  and a link.\n", 1, true), "wrapped at 20 cells:\n" .. t.buffer(preview))
t.lua [[ ned.opt.markdown.preview_width = 100 ]]
t.settle()

t.expect_screen "render"
