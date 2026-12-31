// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Compute decorations only for lines being laid out. Both layout and paint read item
//! payloads, which a listing can refresh after rendering its text.

use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

use ned_base::Pos;
use ned_layout::{DecorSource, DecorVisit};
use ned_text::{DecorLayer, Decoration, Text};
use rustc_hash::FxHasher;

use crate::buffer::Buffer;
use crate::list::ItemPayloads;

#[derive(Clone, Copy, Debug)]
pub struct LineSight<'a> {
    pub text: &'a Text,
    pub items: ItemPayloads<'a>,
    /// Point line and view selection for Paint. Doc must be independent of point.
    pub current: Option<(u32, bool)>,
}

/// Visual-line motion and redisplay must see the same layout.
pub trait LineLook: fmt::Debug + Send + Sync {
    /// Bump when decorations change independently of the text and items.
    fn epoch(&self) -> u64;

    /// Emit both layers, confined to this line. The last line face and band win.
    fn line(&self, sight: &LineSight<'_>, line: u32, f: &mut dyn FnMut(Decoration));
}

#[derive(Clone, Debug)]
pub struct LineLookSlot(pub Arc<dyn LineLook>);

/// A line look can hide text from the cursor through folds or conceals.
pub fn has_look(buffer: &Buffer) -> bool {
    buffer.ext.get::<LineLookSlot>().is_some()
}

#[derive(Clone, Copy, Debug)]
pub struct LineDecor<'a> {
    look: &'a dyn LineLook,
    sight: LineSight<'a>,
    layer: DecorLayer,
    items: u64,
}

impl<'a> LineDecor<'a> {
    pub fn doc(buffer: &'a Buffer) -> Option<Self> {
        Self::of(buffer, DecorLayer::Doc, None)
    }

    pub fn paint(buffer: &'a Buffer, current: (u32, bool)) -> Option<Self> {
        Self::of(buffer, DecorLayer::Paint, Some(current))
    }

    fn of(buffer: &'a Buffer, layer: DecorLayer, current: Option<(u32, bool)>) -> Option<Self> {
        let slot = buffer.ext.get::<LineLookSlot>()?;
        Some(LineDecor {
            look: &*slot.0,
            sight: LineSight {
                text: buffer.text(),
                items: buffer.items.payloads(),
                current,
            },
            layer,
            items: buffer.items.generation(),
        })
    }

    fn epoch(&self) -> u64 {
        let mut h = FxHasher::default();
        (self.look.epoch(), self.layer, self.sight.current, self.items).hash(&mut h);
        h.finish()
    }

    /// Include empty decorations at either endpoint.
    fn each(&self, range: Range<Pos>, f: &mut DecorVisit<'_>) {
        let text = self.sight.text;
        let last = text.line_of(if range.end > range.start {
            range.end - 1
        } else {
            range.start
        });
        for line in text.line_of(range.start)..=last {
            self.look.line(&self.sight, line, &mut |decoration| {
                let r = &decoration.range;
                let wanted = match self.layer {
                    DecorLayer::Doc => decoration.kind.moves_rows(),
                    DecorLayer::Paint => !decoration.kind.moves_rows(),
                    DecorLayer::All => true,
                };
                let on = if r.is_empty() {
                    range.start <= r.start && r.start <= range.end
                } else {
                    r.start < range.end && range.start < r.end
                };
                if wanted && on {
                    f(r.clone(), None, &decoration);
                }
            });
        }
    }
}

#[derive(Debug)]
pub struct WithLines<'a, S> {
    store: S,
    lines: Option<LineDecor<'a>>,
}

impl<'a, S> WithLines<'a, S> {
    pub fn new(store: S, lines: Option<LineDecor<'a>>) -> Self {
        WithLines { store, lines }
    }
}

impl<S: DecorSource> DecorSource for WithLines<'_, S> {
    fn epoch(&self) -> u64 {
        let Some(lines) = &self.lines else {
            return self.store.epoch();
        };
        let mut h = FxHasher::default();
        (self.store.epoch(), lines.epoch()).hash(&mut h);
        h.finish()
    }

    fn each(&self, range: Range<Pos>, f: &mut dyn FnMut(Range<Pos>, &Decoration)) {
        self.each_with_id(range, &mut |range, _, decoration| f(range, decoration));
    }

    fn each_with_id(&self, range: Range<Pos>, f: &mut DecorVisit<'_>) {
        self.store.each_with_id(range.clone(), f);
        if let Some(lines) = &self.lines {
            lines.each(range, f);
        }
    }

    fn is_empty(&self) -> bool {
        self.lines.is_none() && self.store.is_empty()
    }
}
