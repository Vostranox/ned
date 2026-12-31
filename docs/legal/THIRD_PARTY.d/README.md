# Third-party notices

The [terminal binding](terminal.md) and [PTY actor](processes.md) come from herdr
(Apache-2.0). libghostty-vt uses MIT. See [grammars.md](grammars.md) for grammar
licences and queries from Helix (MPL-2.0) and nvim-treesitter (Apache-2.0).

Add one section per source to a Markdown file here. Name the project in `docs/legal/CREDITS.md`.

```markdown
## herdr (Apache-2.0)

Source: https://github.com/herdrdev/herdr, commit <rev>. Modified: <one-line summary>.

- `crates/ned-vt/src/terminal/mod.rs`
- `vendor/libghostty-vt/patches/**`
```

- Start the heading with the project name. End it with the SPDX expression in parentheses.
  Separate multiple expressions with `;`. Omit the licence for a design with no copied code.
- Keep licence texts in `docs/legal/LICENSES/`.
- List every file with a foreign licence. Each path or glob in backticks must match a file.
- Name the project in a comment in each listed source file. For a port, use wording such as
  `Ported from Zed's gpui_wgpu` or name the project and licence together.
- Include the applicable licences in the SPDX header, for example
  `GPL-3.0-or-later AND Apache-2.0`. Keep ned's copyright line.
- For measured or recorded data, use `measured` or `recorded` in the heading and name the source
  in the file.

Run `cargo xtask license` to check the entries and assemble `target/THIRD_PARTY.md`.
This README is excluded.
