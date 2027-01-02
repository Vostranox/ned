// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! The `inline` layout shows only the current candidate's documentation.
//! Filtering and export use the full annotation from [`text`].

use std::borrow::Cow;
use std::sync::Arc;

use ned_text::cluster_cells;
use unicode_segmentation::UnicodeSegmentation;

pub const SEPARATOR: &str = "  ";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldAt {
    Column,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldKind {
    /// Width is in cells. Zero uses the value's own width.
    Value { width: usize },
    /// Use the remaining space and shorten at a word boundary when possible.
    Doc,
    /// A key binding: against the row's right edge in the card and the `list` layout, `(KEY)` in a column.
    Key,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    pub kind: FieldKind,
    pub text: Arc<str>,
}

impl Field {
    pub fn value(text: impl Into<Arc<str>>, width: usize) -> Field {
        Field {
            kind: FieldKind::Value { width },
            text: text.into(),
        }
    }

    pub fn doc(text: impl Into<Arc<str>>) -> Field {
        Field {
            kind: FieldKind::Doc,
            text: text.into(),
        }
    }

    pub fn key(text: impl Into<Arc<str>>) -> Field {
        Field {
            kind: FieldKind::Key,
            text: text.into(),
        }
    }

    pub fn at(&self) -> FieldAt {
        match self.kind {
            FieldKind::Key => FieldAt::Right,
            FieldKind::Value { .. } | FieldKind::Doc => FieldAt::Column,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty() && !matches!(self.kind, FieldKind::Value { width } if width > 0)
    }

    pub fn is_doc(&self) -> bool {
        self.kind == FieldKind::Doc
    }

    pub fn is_key(&self) -> bool {
        self.kind == FieldKind::Key
    }

    pub fn column_text(&self) -> Cow<'_, str> {
        match self.kind {
            FieldKind::Key => Cow::Owned(format!("({})", self.text)),
            FieldKind::Value { .. } | FieldKind::Doc => Cow::Borrowed(&self.text),
        }
    }

    pub fn column_cells(&self) -> usize {
        let own = cells(&self.column_text());
        match self.kind {
            FieldKind::Value { width } => own.max(width),
            FieldKind::Doc | FieldKind::Key => own,
        }
    }
}

pub fn separator_after(field: &Field) -> &'static str {
    match field.kind {
        FieldKind::Key => " ",
        FieldKind::Value { .. } | FieldKind::Doc => SEPARATOR,
    }
}

/// Pad even empty values to keep subsequent columns aligned.
pub fn text(fields: &[Field]) -> String {
    let mut out = String::new();
    let mut shown = fields.iter().filter(|f| !f.is_empty()).peekable();
    while let Some(field) = shown.next() {
        let text = field.column_text();
        out.push_str(&text);
        if shown.peek().is_none() {
            break;
        }
        if let FieldKind::Value { width } = field.kind
            && width > 0
        {
            out.extend(std::iter::repeat_n(' ', width.saturating_sub(cells(&text))));
        }
        out.push_str(separator_after(field));
    }
    out.truncate(out.trim_end().len());
    out
}

pub fn cells(text: &str) -> usize {
    text.graphemes(true)
        .map(|cluster| usize::from(cluster_cells(cluster)))
        .sum()
}

/// Use the same grapheme boundaries for measuring and displaying a shortened column.
pub fn cut(text: &str, most: usize) -> String {
    crate::redisplay::cut(text, most)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_fixed_width_values_pad_the_following_column() {
        let fields = [
            Field::key("C-f"),
            Field::value("界", 3),
            Field::value("", 2),
            Field::value("long", 1),
            Field::doc("Forward"),
        ];
        assert_eq!(text(&fields), "(C-f) 界       long  Forward");
    }
}
