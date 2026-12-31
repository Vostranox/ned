## Zed's completion menu and language adapters (GPL-3.0-or-later)

Source: https://github.com/zed-industries/zed, crates/editor/src/code_context_menus.rs (the menu's and the
documentation aside's widths and gap, the label split at the end of its name with the tail muted, bold
matches) and crates/languages/src/c.rs and crates/languages/src/rust.rs (`label_for_completion`: the labels
of clangd's and rust-analyzer's items and the code they are highlighted in), commit
784e431c42c5c6ef2f10da9b20503a5e8f506df9 (Copyright 2022-2026 Zed Industries, Inc.). Modified: the
behaviour reimplemented for ned's popup, not copied; the name found after the type rather than at the
label's first occurrence of the filter text, plain captures dropped so parameters show dimmer, a bundle of
overloads kept aside.

- `crates/ned-code/src/completion/label.rs`
- `crates/ned-complete/src/inbuffer/menu.rs`
- `crates/ned-complete/src/presenter/style.rs`
- `crates/ned-complete/src/inbuffer/popup.rs`
