// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Conflict markers shared by file, merge view and Git status resolution.

use std::ops::Range;

/// A conflict of a file: the lines of its markers (0-based).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Block {
    pub start: u32,
    /// `|||||||`, in a diff3 conflict.
    pub base: Option<u32>,
    pub middle: u32,
    pub end: u32,
}

impl Block {
    pub fn upper(&self) -> Range<u32> {
        self.start + 1..self.base.unwrap_or(self.middle)
    }

    pub fn base_lines(&self) -> Option<Range<u32>> {
        self.base.map(|base| base + 1..self.middle)
    }

    pub fn lower(&self) -> Range<u32> {
        self.middle + 1..self.end
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Marker {
    Start,
    Base,
    Middle,
    End,
}

fn marker(line: &str, width: usize) -> Option<Marker> {
    let line = line.trim_end_matches(['\n', '\r']);
    let kind = match line.as_bytes().first()? {
        b'<' => Marker::Start,
        b'|' => Marker::Base,
        b'=' => Marker::Middle,
        b'>' => Marker::End,
        _ => return None,
    };
    let lead = line.as_bytes()[0];
    let run = line.bytes().take_while(|b| *b == lead).count();
    if run != width {
        return None;
    }
    let rest = &line[run..];
    // `=======` takes no label; the others take one after a space.
    let fits = match kind {
        Marker::Middle => rest.is_empty(),
        _ => rest.is_empty() || rest.starts_with(' '),
    };
    fits.then_some(kind)
}

#[derive(Clone, Copy, Debug)]
struct Open {
    start: u32,
    base: Option<u32>,
    middle: Option<u32>,
}

impl Open {
    fn markers(self) -> impl Iterator<Item = u32> {
        [Some(self.start), self.base, self.middle].into_iter().flatten()
    }
}

#[derive(Default)]
pub struct Scan {
    pub blocks: Vec<Block>,
    pub stray: Vec<u32>,
}

pub fn scan(text: &str, width: usize) -> Scan {
    let mut out = Scan::default();
    let bytes = text.as_bytes();
    if width >= 7
        && [b"<<<<<<<", b"|||||||", b">>>>>>>"]
            .iter()
            .all(|m| memchr::memmem::find(bytes, *m).is_none())
    {
        return out;
    }
    let mut open: Option<Open> = None;
    for (n, line) in text.split_inclusive('\n').enumerate() {
        let n = u32::try_from(n).unwrap_or(u32::MAX);
        let Some(kind) = marker(line, width) else { continue };
        match (kind, &mut open) {
            (Marker::Start, _) => {
                out.stray.extend(open.iter().flat_map(|o| o.markers()));
                open = Some(Open {
                    start: n,
                    base: None,
                    middle: None,
                });
            }
            (Marker::Base, Some(o)) if o.base.is_none() && o.middle.is_none() => o.base = Some(n),
            (Marker::Middle, Some(o)) if o.middle.is_none() => o.middle = Some(n),
            (
                Marker::End,
                Some(Open {
                    start,
                    base,
                    middle: Some(middle),
                }),
            ) => {
                out.blocks.push(Block {
                    start: *start,
                    base: *base,
                    middle: *middle,
                    end: n,
                });
                open = None;
            }
            // A heading underline outside a block is text. Inside, a second separator
            // leaves no safe way to decide which lines belong to which side.
            (Marker::Middle, None) => {}
            _ => {
                out.stray.extend(open.take().into_iter().flat_map(Open::markers));
                out.stray.push(n);
            }
        }
    }
    out.stray.extend(open.into_iter().flat_map(Open::markers));
    out
}
