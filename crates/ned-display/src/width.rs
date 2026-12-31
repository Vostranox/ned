// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Layout, display columns and rendering must use the same cell widths.

pub use ned_text::cluster_cells;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widths_follow_the_rule() {
        assert_eq!(cluster_cells("a"), 1);
        assert_eq!(cluster_cells("e\u{301}"), 1, "combining marks join their cluster");
        assert_eq!(cluster_cells("本"), 2);
        assert_eq!(cluster_cells("\u{3000}"), 2);
        assert_eq!(cluster_cells("👍"), 2);
        assert_eq!(cluster_cells("👍🏽"), 2);
        assert_eq!(cluster_cells("👩\u{200d}💻"), 2);
        assert_eq!(cluster_cells("❤\u{fe0f}"), 2);
        assert_eq!(cluster_cells("\t"), 0);
        assert_eq!(cluster_cells("\u{1}"), 2);
        assert_eq!(cluster_cells("\x7f"), 2);
        assert_eq!(cluster_cells("\r\n"), 2);
        assert_eq!(cluster_cells("\u{85}"), 4);
        assert_eq!(cluster_cells("\u{a0}"), 1);
        assert_eq!(cluster_cells(""), 0);
    }
}
