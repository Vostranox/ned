// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Order DirectWrite fallback faces from sample runs. CJK fonts share Han code points
//! but draw different forms, so language-specific Han selection takes priority over this order.

use super::FallbackFace;

const JAPANESE: &[&str] = &[
    "Yu Gothic UI",
    "Yu Gothic",
    "Meiryo UI",
    "Meiryo",
    "MS UI Gothic",
    "MS PGothic",
    "MS Gothic",
    "Yu Mincho",
    "MS PMincho",
    "MS Mincho",
];

const SIMPLIFIED_CHINESE: &[&str] = &[
    "Microsoft YaHei UI",
    "Microsoft YaHei",
    "DengXian",
    "SimHei",
    "SimSun",
    "NSimSun",
];

const TRADITIONAL_CHINESE: &[&str] = &[
    "Microsoft JhengHei UI",
    "Microsoft JhengHei",
    "PMingLiU",
    "MingLiU",
    "MingLiU_HKSCS",
];

const KOREAN: &[&str] = &[
    "Malgun Gothic",
    "Gulim",
    "GulimChe",
    "Dotum",
    "DotumChe",
    "Batang",
    "BatangChe",
];

pub(super) fn han_families(locale: &str) -> &'static [&'static str] {
    let locale = locale.to_ascii_lowercase();
    let mut subtags = locale.split(['-', '_']);
    match subtags.next() {
        Some("ja") => JAPANESE,
        Some("ko") => KOREAN,
        Some("zh") => match subtags.next() {
            Some("hant" | "tw" | "hk" | "mo") => TRADITIONAL_CHINESE,
            _ => SIMPLIFIED_CHINESE,
        },
        _ => &[],
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Run {
    /// Index into the mapped fonts, then into the faces once the source has read them.
    pub(super) font: usize,
    /// Its first, middle and last characters.
    pub(super) chars: [char; 3],
    pub(super) samples: u32,
}

/// Keep the primary face first. Each run votes by sample count against other faces
/// covering its characters. Cycles make the initial order significant.
pub(super) fn preferred_order(
    faces: Vec<FallbackFace>,
    runs: &[Run],
    added: Option<FallbackFace>,
) -> Vec<FallbackFace> {
    let n = faces.len();
    let mut wins = vec![0u64; n * n];
    for run in runs {
        for (other, face) in faces.iter().enumerate() {
            if other != run.font && run.chars.iter().any(|&c| face.coverage.contains(c)) {
                wins[run.font * n + other] += u64::from(run.samples);
            }
        }
    }
    let mut order: Vec<usize> = (0..n).collect();
    // Preferences can cycle, so cap the number of passes.
    for _ in 0..n {
        let mut moved = false;
        for i in 1..n {
            for j in i + 1..n {
                let (a, b) = (order[i], order[j]);
                if wins[b * n + a] > wins[a * n + b] {
                    let face = order.remove(j);
                    order.insert(i, face);
                    moved = true;
                }
            }
        }
        if !moved {
            break;
        }
    }
    let mut faces: Vec<Option<FallbackFace>> = faces.into_iter().map(Some).collect();
    order
        .into_iter()
        .filter_map(|i| faces[i].take())
        .chain(added)
        .collect()
}

/// Mapping cost grows with sample count, but sampling every eighth code point
/// can miss fonts Windows uses for newer Latin letters (Arial's U+A7CB, U+1DF25).
/// A stride of four gives four samples per 16-character block. A stride of 64 keeps
/// large blocks such as CJK ideographs and Hangul syllables cheap to map.
pub(super) fn samples() -> impl Iterator<Item = char> {
    const SPARSE: [(u32, u32); 6] = [
        (0x3400, 0x4dc0),
        (0x4e00, 0xa000),
        (0xa000, 0xa4d0),
        (0xac00, 0xd7b0),
        (0x1_7000, 0x1_8d00),
        (0x2_0000, 0x3_2400),
    ];
    (0x20..0x3_2400u32)
        .filter(|&code| {
            if (0xd800..0xf900).contains(&code) {
                false
            } else if SPARSE.iter().any(|(from, to)| (*from..*to).contains(&code)) {
                code % 64 == 0
            } else {
                code % 4 == 0
            }
        })
        .filter_map(char::from_u32)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use super::super::{Coverage, FaceRef, covering, is_han, trim_fallbacks};
    use super::*;

    fn face_of(name: &str, chars: impl IntoIterator<Item = char>) -> FallbackFace {
        FallbackFace {
            face: FaceRef {
                path: PathBuf::from(name),
                index: 0,
                instance: 0,
                name: name.to_owned(),
            },
            coverage: Arc::new(Coverage::of_chars(chars)),
            color: false,
            han_first: false,
        }
    }

    const HAN: char = '\u{65e5}';
    const KANA: char = '\u{3042}';
    const HANGUL: char = '\u{ac00}';
    const SYMBOL: char = '\u{2200}';
    const CIRCLED: char = '\u{2460}';
    const RADICAL: char = '\u{2e80}';
    const RARE_HAN: char = '\u{f900}';

    fn cjk_face(name: &str, han: bool, chars: &[char]) -> FallbackFace {
        let han = samples().filter(|&c| is_han(c)).chain([HAN]).filter(|_| han);
        face_of(name, han.chain(chars.iter().copied()))
    }

    /// Shared circled digits let the preferences form a cycle.
    fn windows_faces(lacking: &str) -> Vec<FallbackFace> {
        let face = |name: &str, han: bool, chars: &[char]| {
            let circled = (name != lacking).then_some(CIRCLED);
            let chars: Vec<char> = chars.iter().copied().chain(circled).collect();
            cjk_face(name, han, &chars)
        };
        vec![
            cjk_face("Consolas", false, &['a']),
            face("Symbol", false, &[SYMBOL]),
            face("Malgun Gothic", true, &[KANA, HANGUL, SYMBOL]),
            face("Yu Gothic UI", true, &[KANA, SYMBOL]),
            face("Microsoft JhengHei UI", true, &[KANA, SYMBOL]),
            face("Microsoft YaHei UI", true, &[KANA, SYMBOL]),
        ]
    }

    fn orders(items: &[usize]) -> Vec<Vec<usize>> {
        if items.is_empty() {
            return vec![Vec::new()];
        }
        let mut all = Vec::new();
        for (at, &first) in items.iter().enumerate() {
            let mut rest = items.to_vec();
            rest.remove(at);
            all.extend(orders(&rest).into_iter().map(|mut order| {
                order.insert(0, first);
                order
            }));
        }
        all
    }

    fn drawn_by(faces: &[FallbackFace], c: char) -> &str {
        covering(faces, c).next().map_or("none", |face| &face.face.name)
    }

    fn ordered(
        locale: &str,
        all: &[FallbackFace],
        named: &[usize],
        runs: &[(&str, char, u32)],
    ) -> Vec<FallbackFace> {
        let own = han_families(locale);
        let mut faces: Vec<_> = [0].iter().chain(named).map(|&i| all[i].clone()).collect();
        for (at, face) in faces.iter_mut().enumerate() {
            face.han_first = at == 0 || own.contains(&&*face.face.name);
        }
        let named_own = faces.iter().skip(1).any(|face| face.han_first);
        let added = own
            .iter()
            .filter(|_| !named_own)
            .find_map(|name| all.iter().find(|face| face.face.name == *name))
            .map(|face| FallbackFace {
                han_first: true,
                ..face.clone()
            });
        let index = |name: &str| faces.iter().position(|face| face.face.name == name);
        let runs: Vec<_> = runs
            .iter()
            .map(|&(name, c, samples)| Run {
                font: index(name).unwrap(),
                chars: [c; 3],
                samples,
            })
            .collect();
        trim_fallbacks(preferred_order(faces, &runs, added), false)
    }

    const LANGUAGES: [(&str, &str, &str); 4] = [
        ("ja-JP", "Yu Gothic UI", "Microsoft JhengHei UI"),
        ("ko-KR", "Malgun Gothic", "Microsoft JhengHei UI"),
        ("zh-CN", "Microsoft YaHei UI", "Microsoft JhengHei UI"),
        ("zh-TW", "Microsoft JhengHei UI", "Yu Gothic UI"),
    ];

    fn check_every_order(locale: &str, own: &str, runs: &[(&str, char, u32)]) {
        let all = windows_faces(own);
        let wrong: Vec<_> = orders(&[1, 2, 3, 4, 5])
            .into_iter()
            .map(|named| ordered(locale, &all, &named, runs))
            .inspect(|faces| {
                assert_eq!(faces[0].face.name, "Consolas", "the primary face stays first");
            })
            .filter(|faces| drawn_by(faces, HAN) != own)
            .map(|faces| faces.into_iter().map(|face| face.face.name).collect::<Vec<_>>())
            .collect();
        assert!(
            wrong.is_empty(),
            "{locale}: {} of 120 orders are wrong, the first: {:?}",
            wrong.len(),
            wrong[0]
        );
    }

    #[test]
    fn the_languages_own_face_draws_han_when_the_preferences_form_a_cycle() {
        for (locale, own, other) in LANGUAGES {
            let runs = [(own, HAN, 300), (other, CIRCLED, 40), ("Symbol", SYMBOL, 30)];
            check_every_order(locale, own, &runs);
        }
    }

    #[test]
    fn a_face_that_comes_after_the_languages_own_for_han_keeps_its_symbols() {
        let common = samples().filter(|&c| is_han(c) && c != RARE_HAN);
        let all = [
            cjk_face("Consolas", false, &['a']),
            face_of("Yu Gothic UI", common.chain([HAN, KANA])),
            cjk_face("Malgun Gothic", true, &[HANGUL, CIRCLED]),
            cjk_face("Symbol", false, &[SYMBOL, CIRCLED]),
            cjk_face("Meiryo UI", true, &[KANA, RADICAL]),
        ];
        let runs = [
            ("Yu Gothic UI", HAN, 300),
            ("Yu Gothic UI", KANA, 40),
            ("Malgun Gothic", HANGUL, 170),
            ("Malgun Gothic", CIRCLED, 20),
            ("Symbol", SYMBOL, 60),
            ("Meiryo UI", RADICAL, 5),
        ];
        for named in orders(&[1, 2, 3, 4]) {
            let faces = ordered("ja-JP", &all, &named, &runs);
            assert_eq!(drawn_by(&faces, RARE_HAN), "Meiryo UI", "{named:?}");
            for (name, c, _) in runs {
                assert_eq!(drawn_by(&faces, c), name, "{c:?}, {named:?}");
            }
        }
    }
}
