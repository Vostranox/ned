// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Rasterize sprites at the exact cell size. A font's box glyphs assume its own line
//! height and can leave seams between rows. Icons follow the text metrics instead.

mod boxes;
mod canvas;
mod commit_graph;
mod graph;
mod icons;
mod shapes;

pub(crate) use graph::Piece;
pub(crate) use icons::IconSprite;
use ned_display::{FringeBitmap, GraphCell};
pub(crate) use shapes::{hatch_period, underline_height};

use ned_platform::fonts::GlyphImage;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Sprite {
    Box(char),
    Block(char),
    /// A powerline shape, U+E0B0–U+E0BF. U+E0B4 and U+E0B6 are the mode line's caps.
    Powerline(char),
    Underline(Pattern),
    /// One cell of the hatch of a filler row; the phase lines the stripes up across cells.
    Hatch(u16),
    Fringe(FringeBitmap),
    Graph(Piece),
    /// Commit graphs encode each cell as one private-use character in U+100000–U+1003FF.
    CommitGraph(GraphCell),
    Icon(IconSprite),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Pattern {
    Wave,
    Dots,
    Dashes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SpriteKey {
    pub sprite: Sprite,
    pub w: u16,
    pub h: u16,
    /// The thickness of a light line in pixels; a version-control mark's bar width.
    pub thickness: u8,
}

pub(crate) fn of_char(c: char) -> Option<Sprite> {
    match c {
        '\u{2500}'..='\u{257f}' => Some(Sprite::Box(c)),
        '\u{2580}'..='\u{259f}' => Some(Sprite::Block(c)),
        '\u{e0b0}'..='\u{e0bf}' => Some(Sprite::Powerline(c)),
        _ => GraphCell::of_char(c).map(Sprite::CommitGraph),
    }
}

/// Scale line thickness with the surrounding text.
pub(crate) fn thickness(cell_w: u16) -> u8 {
    u8::try_from((u32::from(cell_w) + 4) / 8)
        .unwrap_or(u8::MAX)
        .max(1)
}

pub(crate) fn rasterize(key: SpriteKey) -> Option<GlyphImage> {
    if key.w == 0 || key.h == 0 {
        return None;
    }
    if let Sprite::Icon(icon) = key.sprite
        && icon.shape == ned_display::IconShape::Spinner
    {
        return icons::spinner_sheet(icon, key.w, key.h);
    }
    let mut canvas = canvas::Canvas::new(key.w, key.h);
    let t = u32::from(key.thickness.max(1));
    let drawn = match key.sprite {
        Sprite::Box(c) => boxes::draw_box(&mut canvas, c, t),
        Sprite::Block(c) => boxes::draw_block(&mut canvas, c),
        Sprite::Powerline(c) => shapes::draw_powerline(&mut canvas, c, t),
        Sprite::Underline(pattern) => shapes::draw_underline(&mut canvas, pattern, t),
        Sprite::Hatch(phase) => shapes::draw_hatch(&mut canvas, phase, t),
        Sprite::Fringe(FringeBitmap::Vcs(kind)) => shapes::draw_vcs(&mut canvas, kind, t),
        Sprite::Fringe(bitmap) => shapes::draw_fringe(&mut canvas, bitmap),
        Sprite::Graph(piece) => graph::draw_graph(&mut canvas, piece, t),
        Sprite::CommitGraph(cell) => commit_graph::draw_graph(&mut canvas, cell, t),
        Sprite::Icon(icon) => icons::draw_icon(&mut canvas, icon),
    };
    drawn.then(|| canvas.into_glyph())
}
