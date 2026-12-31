// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The scanners are ported from GNU Emacs's src/syntax.c (docs/legal/THIRD_PARTY.d/editor-ports.md).
//! Positions are byte offsets. Scanners step by character.

pub mod columns;
pub mod comment;
pub mod cursor;
pub mod join;
pub mod lang;
pub mod lexical;
pub mod newcomment;
pub mod node;
pub mod overrides;
pub mod paragraph;
pub mod ppss;
pub mod python;
pub mod sexp;
pub mod standard;
pub mod table;
mod unicode;
pub mod words;

use std::cell::{Cell, OnceCell};
use std::ops::Range;
use std::sync::Arc;

use ned_base::Pos;
use ned_text::{Text, TxMap};

pub use cursor::CharCursor;
pub use lang::SyntaxDef;
pub use overrides::Overrides;
pub use ppss::{FontCheckpoints, Ppss, PpssCache, Region, RegionKind, ScanState};
pub use sexp::ScanError;
pub use table::{Class, CommentStyle, Entry, Flags, SyntaxTable};

/// Python block motion and indentation must use the same buffer-adjusted widths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IndentWidths {
    pub offset: u32,
    pub tab_width: u32,
}

/// Build one view per operation. Caching the current rope chunk makes it `!Sync`.
pub struct Syntax<'a> {
    chars: CharCursor<'a>,
    def: &'a SyntaxDef,
    overrides: &'a Overrides,
    through: &'a [Arc<TxMap>],
    moved: OnceCell<Overrides>,
    /// Cache the last override index for O(1) sequential scans.
    finger: Cell<usize>,
    cache: Option<&'a PpssCache>,
    bounds: Range<Pos>,
    fontify: bool,
}

impl<'a> Syntax<'a> {
    pub fn new(text: &'a Text, def: &'a SyntaxDef, overrides: &'a Overrides, cache: &'a PpssCache) -> Self {
        Self {
            chars: CharCursor::new(text),
            def,
            overrides,
            through: &[],
            moved: OnceCell::new(),
            finger: Cell::new(0),
            cache: Some(cache),
            bounds: 0..text.len(),
            fontify: false,
        }
    }

    /// Use a separate cache for fontification. Its lexical corrections can change
    /// parse states at the same positions.
    pub fn fontifying(
        text: &'a Text,
        def: &'a SyntaxDef,
        overrides: &'a Overrides,
        cache: Option<&'a PpssCache>,
    ) -> Self {
        Self {
            chars: CharCursor::new(text),
            def,
            overrides,
            through: &[],
            moved: OnceCell::new(),
            finger: Cell::new(0),
            cache,
            bounds: 0..text.len(),
            fontify: true,
        }
    }

    /// This syntax with overrides from the tree before the edits in `maps`, oldest first.
    /// A lookup maps its position back through the edits without remapping every override on
    /// each keystroke. Newly inserted text has no override.
    pub fn through(mut self, maps: &'a [Arc<TxMap>]) -> Self {
        self.through = maps;
        self.moved.take();
        self
    }

    /// This syntax restricted to `bounds`. Scans stop at its edges and parsing starts at its beginning.
    /// Use [`Self::narrowed_with`] for repeated queries to avoid rescanning from that edge.
    pub fn narrowed(&self, bounds: Range<Pos>) -> Self {
        let end = self.char_start(bounds.end);
        Self {
            chars: CharCursor::new(self.text()),
            def: self.def,
            overrides: self.overrides,
            through: self.through,
            moved: OnceCell::new(),
            finger: Cell::new(0),
            cache: None,
            bounds: self.char_start(bounds.start).min(end)..end,
            fontify: self.fontify,
        }
    }

    /// Use a scratch cache specific to this narrowing. Parse states start at its left edge.
    pub fn narrowed_with<'c>(&self, bounds: Range<Pos>, cache: &'c PpssCache) -> Syntax<'c>
    where
        'a: 'c,
    {
        let end = self.char_start(bounds.end);
        Syntax {
            chars: CharCursor::new(self.text()),
            def: self.def,
            overrides: self.overrides,
            through: self.through,
            moved: OnceCell::new(),
            finger: Cell::new(0),
            cache: Some(cache),
            bounds: self.char_start(bounds.start).min(end)..end,
            fontify: self.fontify,
        }
    }

    #[inline]
    pub fn begin(&self) -> Pos {
        self.bounds.start
    }

    #[inline]
    pub fn end(&self) -> Pos {
        self.bounds.end
    }

    /// The whole text, including any part outside the narrowing.
    #[inline]
    pub fn text(&self) -> &'a Text {
        self.chars.text()
    }

    #[inline]
    pub fn chars(&self) -> &CharCursor<'a> {
        &self.chars
    }

    #[inline]
    pub fn def(&self) -> &'a SyntaxDef {
        self.def
    }

    /// The first call moves all overrides through any edits since the parse.
    pub fn overrides(&self) -> &Overrides {
        if self.through.is_empty() {
            self.overrides
        } else {
            self.moved
                .get_or_init(|| self.overrides.moved_through(self.through))
        }
    }

    #[inline]
    fn lexical(&self) -> Option<lexical::Lexical> {
        if self.fontify {
            self.def.fontify.lexical
        } else {
            None
        }
    }

    #[inline]
    pub fn len(&self) -> Pos {
        self.chars.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    #[inline]
    pub fn char_at(&self, pos: Pos) -> Option<char> {
        self.chars.at(pos)
    }

    #[inline]
    pub fn next(&self, pos: Pos) -> Pos {
        self.chars.next(pos)
    }

    #[inline]
    pub fn prev(&self, pos: Pos) -> Pos {
        self.chars.prev(pos)
    }

    /// The end of the text counts as whitespace.
    #[inline]
    pub fn entry(&self, pos: Pos) -> Entry {
        match self.chars.at(pos) {
            Some(c) => self.entry_of(pos, c),
            None => Entry::new(Class::Whitespace),
        }
    }

    #[inline]
    pub(crate) fn step(&self, pos: Pos) -> Option<(char, Entry, Pos)> {
        let (c, next) = self.chars.at_and_next(pos)?;
        Some((c, self.entry_of(pos, c), next))
    }

    #[inline]
    fn entry_of(&self, pos: Pos, c: char) -> Entry {
        if !self.overrides.is_empty()
            && let Some(entry) = if self.through.is_empty() {
                self.overrides.get_near(pos, &self.finger)
            } else {
                self.override_through(pos)
            }
        {
            return entry;
        }
        self.def.table.get(c)
    }

    /// Keep edit mapping out of the scan loop for up-to-date trees.
    #[cold]
    #[inline(never)]
    fn override_through(&self, pos: Pos) -> Option<Entry> {
        let at = overrides::old_position_through(self.through, pos)?;
        self.overrides.get_near(at, &self.finger)
    }

    #[inline]
    pub fn class(&self, pos: Pos) -> Class {
        self.entry(pos).class()
    }

    #[inline]
    fn ignore_comments(&self) -> bool {
        self.def.ignore_comments
    }

    /// Whether the character at `pos` is quoted: an odd number of escape or character-quote characters
    /// precede it.
    pub fn char_quoted(&self, mut pos: Pos) -> bool {
        let mut quoted = false;
        while pos > self.begin() {
            pos = self.prev(pos);
            match self.class(pos) {
                Class::Escape | Class::CharQuote => quoted = !quoted,
                _ => break,
            }
        }
        quoted
    }

    #[inline]
    pub fn line_start(&self, pos: Pos) -> Pos {
        self.chars.line_start(pos)
    }

    #[inline]
    pub fn line_end(&self, pos: Pos) -> Pos {
        self.chars.line_end(pos)
    }
}
