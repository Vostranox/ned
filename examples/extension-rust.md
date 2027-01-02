<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2027 Vostranox -->

# Build a standalone Rust extension

Start with [the Hello extension](../crates/ned-ext/src/bin/ned-ext-hello.rs).
These commands create a project outside ned. Set `src` to your checkout and run
them from the directory where you want to create `my-hello`.

```sh
(
  set -e
  src="$HOME/src/ned"
  cargo new --bin my-hello
  cd my-hello
  cp "$src/crates/ned-ext/src/bin/ned-ext-hello.rs" src/main.rs
  cp "$src/Cargo.lock" .
  cargo add --path "$src/crates/ned-ext"
  cargo add --path "$src/crates/ned-api-proto"
  cargo add serde_json@1
  cargo add tokio@1 --features macros,rt
  cargo build
)
```

The lockfile starts you with ned’s dependency versions. Keep the source checkout
available for the two path dependencies.

In `init.lua`, replace the path below with your binary’s absolute path.
Remove any other Hello example first. They all register `hello.greet`.

```lua
ned.extension.add("hello", {
  program = "/path/to/my-hello/target/debug/my-hello",
})
```

Run `M-x settings.reload` in a regular ned session. Check `M-x extensions.list`,
then try `M-x hello.lines` in a text buffer.

To change the greeting, edit `src/main.rs` and run `cargo build` in `my-hello`.
Run `M-x lua.eval_expression` and enter `ned.extension.restart("hello")`.
Try `M-x hello.greet` again.

For direct access to editor state, see [built-in Rust features](../docs/guides/extending.md#build-a-feature-into-ned).
