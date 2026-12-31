## Zed's expanded diff hunks (GPL-3.0-or-later)

Source: https://github.com/zed-industries/zed, crates/editor/src/git.rs (`toggle_selected_diff_hunks`,
`toggle_all_diff_hunks`, `clear_expanded_diff_hunks` on `editor::Cancel`), crates/editor/src/element.rs
(the deleted lines' block above the hunk, the added and deleted backgrounds, `layout_word_diff_highlights`)
and crates/buffer_diff/src/buffer_diff.rs (word diffs only for a modified hunk that keeps its line count, at
most `MAX_WORD_DIFF_LINE_COUNT` = 5 lines), commit 784e431c42c5c6ef2f10da9b20503a5e8f506df9 (Copyright
2022-2026 Zed Industries, Inc.). Modified: the behaviour and look reimplemented for ned's git gutter, not
copied; the tints are the modern diff look's faces, the hunk at point hides when point leaves it or the
buffer is edited, and diff-hl's popup keys stand for Zed's hunk controls.

- `crates/ned-git-ui/src/gutter_ui.rs`
- `crates/ned-git/src/diff_model.rs` (`refine_change`)
