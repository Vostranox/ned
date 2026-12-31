<!-- SPDX-License-Identifier: GPL-3.0-or-later -->
<!-- Copyright (C) 2026 Vostranox -->

# Extending ned

To share commands or add a file type, put the code in a package. The walkthrough in `docs/plugins/README.md` starts with a greeting
and shows how to test it.

## Load a Lua package

To try the INI mode, add this to `init.lua`. Change the path to your copy of the examples,
then run `\[settings.reload]` and open an INI file.

```lua
ned.pkg.add { "ini-mode", dir = "~/src/ned/examples/mode-lua" }
```

The INI package's grammar runs native code. ned asks whether you trust its source
even with `language.auto_install` enabled. Use `\[language.install]` to reconsider a refusal.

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

Set the program path in `init.lua` to the binary you built.

```lua
ned.extension.add("hello", {
  program = "~/src/ned/target/release/ned-ext-hello",
  options = { ["hello.greeting"] = "Howdy" },   -- set once the extension defines it
})
```

ned starts the program once its server is listening. Check the process with `\[extensions.list]`.
In the sample, `Extension::connect().await` connects to ned. The extension registers its commands,
option and binding before `ext.run().await` handles calls.

For the protocol, run `ned api schema` in a shell and find the *extension.attach* method.

## Build a feature into ned

From the source root, run `cargo xtask new-feature wordstats`, then `cargo build -p ned`.
This creates `crates/ned-wordstats` from `examples/feature-rust` and links it into the editor.
Use `\[help.search]` in the new build to find its commands and options.
