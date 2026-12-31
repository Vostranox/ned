// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Position inline images during layout so they scroll with their rows.
//! Include image generations in view signatures even when the text is unchanged.

use ned_base::{DecorId, ViewId};
use ned_display::{DisplayRow, HitTarget, Image, RowKind};
use rustc_hash::FxHashMap;

use crate::editor::Editor;
use crate::ext::Extensions;

/// Who placed a view's images: each writer replaces only its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageWriter {
    Show,
    Inline,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placed {
    /// The image and its rectangle in physical pixels.
    pub image: Image,
    /// `y` is relative to the first row.
    pub rows: Option<DecorId>,
}

#[derive(Debug, Default)]
pub struct ViewImages {
    views: FxHashMap<ViewId, (u64, FxHashMap<ImageWriter, Vec<Placed>>)>,
    /// The last generation given out: never 0, which stands for a view without images.
    generation: u64,
}

impl ViewImages {
    pub fn set(ed: &mut Editor, view: ViewId, writer: ImageWriter, images: Vec<Placed>) {
        let this = ed.ext.get_or_default::<ViewImages>();
        this.generation += 1;
        let generation = this.generation;
        let (at, writers) = this.views.entry(view).or_default();
        *at = generation;
        if images.is_empty() {
            writers.remove(&writer);
        } else {
            writers.insert(writer, images);
        }
        if writers.is_empty() {
            this.views.remove(&view);
        }
    }

    pub fn clear(ed: &mut Editor, view: ViewId, writer: ImageWriter) {
        let shows = ed
            .ext
            .get::<ViewImages>()
            .and_then(|this| this.views.get(&view))
            .is_some_and(|(_, writers)| writers.contains_key(&writer));
        if shows {
            ViewImages::set(ed, view, writer, Vec::new());
        }
    }

    pub(crate) fn generation(ext: &Extensions, view: ViewId) -> u64 {
        ext.get::<ViewImages>()
            .and_then(|this| this.views.get(&view))
            .map_or(0, |(generation, _)| *generation)
    }

    pub(crate) fn of(ext: &Extensions, view: ViewId, rows: &[impl AsRef<DisplayRow>]) -> Vec<Image> {
        let Some((_, writers)) = ext.get::<ViewImages>().and_then(|this| this.views.get(&view)) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for writer in [ImageWriter::Show, ImageWriter::Inline] {
            for placed in writers.get(&writer).into_iter().flatten() {
                match placed.rows {
                    None => out.push(placed.image),
                    Some(decor) => out.extend(over_rows(placed.image, decor, rows)),
                }
            }
        }
        out
    }

    pub(crate) fn retain(ed: &mut Editor) {
        let Editor { views, ext, .. } = ed;
        if let Some(this) = ext.get_mut::<ViewImages>() {
            this.views.retain(|id, _| views.contains_key(*id));
        }
    }
}

/// If the viewport starts inside a picture, its first reserved row lies above it.
fn over_rows(mut image: Image, decor: DecorId, rows: &[impl AsRef<DisplayRow>]) -> Option<Image> {
    let mut y = 0i64;
    for row in rows {
        let row = row.as_ref();
        let first = row.map.stops.first().map(|s| s.target);
        if let RowKind::Virtual { decor_row, .. } = row.kind
            && let Some(HitTarget::Virtual { decor: d, .. }) = first
            && d == decor
        {
            let top = y - i64::from(decor_row) * i64::from(row.height);
            image.rect.y = i32::try_from(top + i64::from(image.rect.y)).ok()?;
            return Some(image);
        }
        y += i64::from(row.height);
    }
    None
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::buffer::BufferSpec;
    use crate::image::place_inline;
    use crate::view::view::with_layout;

    #[test]
    fn pictures_on_one_line_start_at_their_own_reserved_rows() {
        let mut ed = Editor::new(ned_display::RouteEpoch::new());
        let buf = ed.create_buffer(BufferSpec::scratch("preview").with_text(ned_text::Text::from("abc")));
        let frame = ed.create_frame(buf, (640, 480), 1.0);
        let view = ed.focused_view(frame).unwrap();
        let a = place_inline(&mut ed, buf, 0, Path::new("a.png"), 2).unwrap();
        let b = place_inline(&mut ed, buf, 0, Path::new("b.png"), 2).unwrap();
        let rows = with_layout(&mut ed, view, |layout, doc| {
            layout.set_rows(5);
            let sels = ned_text::SelectionSet::new(0);
            let mut merge = ned_layout::TopWins;
            let mut paint = ned_layout::Paint::new(&sels, &mut merge);
            layout.build(doc, &mut paint).rows
        })
        .unwrap();
        let image = Image {
            id: ned_display::ImageId(1),
            rect: Default::default(),
            fit: Default::default(),
        };
        let height = i32::from(rows[0].height);
        assert_eq!(over_rows(image, a, &rows).unwrap().rect.y, height);
        assert_eq!(over_rows(image, b, &rows).unwrap().rect.y, 3 * height);
        assert_eq!(over_rows(image, b, &rows[4..]).unwrap().rect.y, -height);
    }
}
