## GNU Emacs's bookmark relocation

Source: https://git.savannah.gnu.org/cgit/emacs.git, lisp/bookmark.el (`bookmark-default-handler`).
ned follows the same search order after edits, looking forward for the text after the bookmark,
then backward for the text before it.

- `crates/ned-store/src/schema/bookmarks.rs`
- `crates/ned-complete/src/pickers/pins.rs`

## prescient.el's model of recent and frequent picks

Source: https://github.com/radian-software/prescient.el, prescient.el.
ned follows prescient's model of recent picks and decaying frequencies. Its journal restores
that state from a snapshot and one record per subsequent pick.

- `crates/ned-store/src/schema/frecency.rs`
- `crates/ned-complete/src/history.rs`
- `crates/ned-match/src/frecency.rs`
