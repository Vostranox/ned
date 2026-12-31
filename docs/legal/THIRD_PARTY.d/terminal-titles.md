# Terminal titles

## herdr (Apache-2.0)

Source: https://github.com/herdrdev/herdr, commit dec3156a6f795450d1b1b634f0a0d5cefd056ee3. Modified: the
terminal title rule follows herdr's `stripped_terminal_title` (its src/terminal/title.rs): one leading Braille
or Claude Code activity glyph followed by a space or the end is dropped. ned's function is written anew (no
code copied); the glyph set is herdr's.

- `crates/ned-term/src/manager.rs`
