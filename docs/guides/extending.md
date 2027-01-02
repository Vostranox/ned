<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026-2027 Vostranox -->

# Extending ned

To share commands or add a file type, put the code in a package. The walkthrough
in `docs/plugins/README.md` starts with a greeting and shows how to test it.

## Load a Lua package

ned already recognizes INI files. The sample package adds commands to count
sections and jump between them. Add this to `init.lua` and change the path
to your copy of the examples.

```lua
ned.pkg.add { "ini-mode", dir = "~/src/ned/examples/mode-lua" }
```

Run `\[settings.reload]` and open an INI file with two sections. The grammar
runs native code, so ned asks whether you trust its source even with
`language.auto_install` enabled. Use `\[language.install]` to reconsider a refusal.

Try `ini.sections` and `ini.next_section` with `\[command.execute]`. Both
commands work even if you declined to build the grammar.

- Edit `languages/ini/language.toml` for file detection, comments and indentation.
  See the `languages` guide for adding a grammar.
- Change `languages/ini/queries/highlights.scm` to highlight different parts of the file.
- Open `lua/ini_mode/init.lua` to see how the mode jumps between sections.
  After editing the module, run `\[pkg.reload]` and choose `ini-mode`.

## Run a Rust extension

Build the sample in `crates/ned-ext/src/bin/ned-ext-hello.rs` from the source root.

```sh
cargo build --release -p ned-ext
```

If you tried the `ned-hello` Lua package, remove its declaration first. Both
examples define `hello.greet`. Set the program path in `init.lua` to the binary you built.

```lua
-- Register the hello extension
ned.extension.add("hello", {
  program = "~/src/ned/target/release/ned-ext-hello",
  options = { ["hello.greeting"] = "Howdy" },   -- set once the extension defines it
})
```

Run `\[settings.reload]`. Once ned's server is listening, ned starts the program.
Check its status with `\[extensions.list]` and run `hello.greet` with `\[command.execute]`.
You should see “Howdy from the hello extension”. Try `hello.lines` to read the
current buffer from the separate process.

In the sample, `Extension::connect().await` connects to ned. The extension registers its commands,
option and binding before `ext.run().await` handles calls.

For the protocol, run `ned api schema` in a shell and find the *extension.attach* method.

## Build a feature into ned

Use `examples/feature-rust` as a template when you need direct access to editor
state. Run these commands in a working copy of ned. The first creates
`crates/ned-wordstats`, edits the workspace manifests and registers the feature.

```sh
# Build a word counter into ned
cargo xtask new-feature wordstats
cargo test -p ned-wordstats
cargo build -p ned
./target/debug/ned-editor -Q
```

In the new editor, type `one two` on the first line and `three` on the second.
Run `wordstats.count` with `\[command.execute]`. With no final newline you get
`2 lines, 3 words, 13 characters`.

Use `\[lua.eval_expression]` to try `ned.opt.wordstats.words_only = true`.
Run the command again to see `3 words`. To bind it, evaluate
`ned.keymap.set("global", "C-c w", "wordstats.count")`.

In `crates/ned-wordstats/src/count.rs`, `install` registers the command and option.
The counter runs on the editor thread. For work that can take longer, see the
cancellable background task in `crates/ned-edit/src/count.rs`.
Run `cargo xtask stubs` after changing commands or options to update Lua completion.
