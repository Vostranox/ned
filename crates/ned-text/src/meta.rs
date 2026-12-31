// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use encoding_rs::{Encoding, UTF_8};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Eol {
    #[default]
    Lf,
    CrLf,
    Cr,
}

impl Eol {
    pub const fn line_break(self) -> &'static str {
        match self {
            Eol::Lf => "\n",
            Eol::CrLf => "\r\n",
            Eol::Cr => "\r",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextMeta {
    /// Text stays UTF-8 in memory and is re-encoded on save.
    pub encoding: &'static Encoding,
    pub bom: bool,
    pub eol: Eol,
}

impl Default for TextMeta {
    fn default() -> Self {
        Self {
            encoding: UTF_8,
            bom: false,
            eol: Eol::Lf,
        }
    }
}
