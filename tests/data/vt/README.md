# Terminal fixtures

Inputs and goldens for `crates/ned-vt/tests/`. Reference recordings live in
`tests/data/oracles/term/`. `cell-layout.json` comes from `ghostty_type_json()` in the
vendored libghostty build (schema 1, x86_64 Linux).

Start each new `extract/*.vt` stream with `# size COLSxROWS`. File newlines are ignored.
Use `\e` for ESC, `\a` for BEL and `\\` for a literal backslash. Streams also accept
`\r`, `\n`, `\xNN` and `\u{…}`.

Run `cargo xtask bless term-keys`, `cargo xtask bless term-extract` or
`cargo xtask bless term-osc` to update the corresponding goldens.
See [osc133/README.md](osc133/README.md) to record shell sessions.
