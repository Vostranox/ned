// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use ned_base::{ScriptRef, ScriptSlots};
use proptest::prelude::*;

#[test]
fn handles_from_a_different_table_miss_even_at_the_same_generation() {
    let mut left = ScriptSlots::new();
    let mut right = ScriptSlots::new();
    let a = left.insert("left");
    let b = right.insert("right");
    assert_eq!((a.id(), a.generation()), (b.id(), b.generation()));
    assert_eq!(right.get(&a), None);
}

#[test]
fn reused_slots_reject_stale_generations() {
    let mut slots = ScriptSlots::new();
    let old = slots.insert("old");
    let (id, old_generation) = (old.id(), old.generation());
    drop(old);
    slots.collect_released(|_| {});

    let new = slots.insert("new");
    assert_eq!(new.id(), id, "the freed slot is reused");
    assert_ne!(new.generation(), old_generation);
    assert_eq!(slots.get_slot(id, old_generation), None, "a stale lookup misses");
    assert_eq!(slots.get(&new), Some(&"new"));
}

#[derive(Clone, Debug)]
enum Op {
    Insert,
    Clone(usize),
    Drop(usize),
    Collect,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        Just(Op::Insert),
        any::<usize>().prop_map(Op::Clone),
        any::<usize>().prop_map(Op::Drop),
        Just(Op::Collect),
    ]
}

proptest! {
    /// Against a reference model: every value is released exactly once, after its last handle dropped,
    /// and every live handle reaches its own value.
    #[test]
    fn clones_and_drops_match_the_model(ops in prop::collection::vec(op(), 1..200)) {
        let mut slots = ScriptSlots::new();
        let mut next_value = 0u32;
        let mut handles: Vec<(ScriptRef, u32)> = Vec::new();
        let mut released: Vec<u32> = Vec::new();
        for op in ops {
            match op {
                Op::Insert => {
                    handles.push((slots.insert(next_value), next_value));
                    next_value += 1;
                }
                Op::Clone(i) if !handles.is_empty() => {
                    let (h, v) = handles[i % handles.len()].clone();
                    handles.push((h, v));
                }
                Op::Drop(i) if !handles.is_empty() => {
                    handles.swap_remove(i % handles.len());
                }
                Op::Collect => {
                    slots.collect_released(|v| released.push(v));
                }
                Op::Clone(_) | Op::Drop(_) => {}
            }
            for (h, v) in &handles {
                prop_assert_eq!(slots.get(h), Some(v));
            }
        }
        handles.clear();
        slots.collect_released(|v| released.push(v));
        released.sort_unstable();
        prop_assert_eq!(released, (0..next_value).collect::<Vec<_>>());
        prop_assert!(slots.is_empty());
    }
}
