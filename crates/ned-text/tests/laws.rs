// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Mapping through a composition can differ from mapping each edit in turn because
//! composition merges touching edits and loses their internal boundaries.

mod common;

use common::{change, edit_seeds, text};
use ned_text::{Assoc, ChangeSet, Text};
use proptest::prelude::*;

fn applied(t: &str, cs: &ChangeSet) -> String {
    let mut text = Text::from(t);
    cs.apply(&mut text);
    text.rope().to_string()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn compose_equals_applying_in_turn(t in text(), a in edit_seeds(), b in edit_seeds()) {
        let a = change(&t, &a);
        let middle = applied(&t, &a);
        let b = change(&middle, &b);
        prop_assert_eq!(applied(&t, &a.compose(&b)), applied(&middle, &b));
    }

    #[test]
    fn the_inverse_restores_the_text(t in text(), seeds in edit_seeds()) {
        let cs = change(&t, &seeds);
        let mut text = Text::from(t.as_str());
        let inverse = cs.apply(&mut text);
        prop_assert_eq!(inverse.clone(), cs.invert(&Text::from(t.as_str())));
        inverse.apply(&mut text);
        prop_assert_eq!(text.rope().to_string(), t.clone());
        prop_assert_eq!(applied(&t, &cs.compose(&inverse)), t, "a change then its inverse changes nothing");
    }

    #[test]
    fn map_is_monotone(t in text(), seeds in edit_seeds()) {
        let cs = change(&t, &seeds);
        for assoc in [Assoc::Before, Assoc::After] {
            let mapped: Vec<usize> = (0..=t.len()).map(|p| cs.map(p, assoc)).collect();
            prop_assert!(mapped.windows(2).all(|w| w[0] <= w[1]), "{:?}: {:?}", assoc, mapped);
        }
        prop_assert_eq!(cs.map(t.len(), Assoc::After), cs.len_after());
        prop_assert_eq!(cs.map(0, Assoc::Before), 0);
        for p in 0..=t.len() {
            prop_assert!(cs.map(p, Assoc::Before) <= cs.map(p, Assoc::After));
        }
    }

    #[test]
    fn compose_is_associative(t in text(), a in edit_seeds(), b in edit_seeds(), c in edit_seeds()) {
        let a = change(&t, &a);
        let ta = applied(&t, &a);
        let b = change(&ta, &b);
        let c = change(&applied(&ta, &b), &c);
        prop_assert_eq!(a.compose(&b).compose(&c), a.compose(&b.compose(&c)));
    }

    #[test]
    fn change_sets_stay_canonical(t in text(), a in edit_seeds(), b in edit_seeds()) {
        let a = change(&t, &a);
        let b = change(&applied(&t, &a), &b);
        for cs in [&a, &b, &a.compose(&b)] {
            let edits = cs.edits();
            prop_assert!(edits.iter().all(|e| !(e.at.is_empty() && e.text.is_empty())), "no empty edit");
            prop_assert!(edits.windows(2).all(|w| w[0].at.end < w[1].at.start), "edits never touch");
        }
    }
}
