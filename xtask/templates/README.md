# SPDX header templates

- `header-ned.txt`: every file ned writes. `cargo xtask skeleton` stamps it on generated files.
- `header-herdr.txt`: Rust files derived from herdr (Apache-2.0, §4(b) change notice); list each such
  file in the creating package's `docs/legal/THIRD_PARTY.d/<package>.md`.

Replace `{year}`, `{rev}` and `{summary}`, and adapt the comment marker: `//` for Rust and WGSL, `--` for
Lua, `#` for TOML, YAML, shell and Python, `;` for queries. `cargo xtask license` checks the headers.
