// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Stored pins merge by slot, other bookmarks by name.
//! As in Emacs's `bookmark-default-handler`, search forward for `front`, then back for `rear`.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use super::{merge_keyed, merge_removals};
use crate::document::DocSchema;
use crate::{StoreError, unix_seconds};

/// The number of characters kept on each side of a bookmark.
pub const CONTEXT_CHARS: usize = 16;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct BookmarkPos {
    /// The line, from 0.
    pub line: u32,
    /// The column, from 0.
    pub col: u32,
    pub byte: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Bookmark {
    pub name: String,
    /// For `text` pins, [`Self::front`] holds the text itself.
    pub kind: String,
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pos: Option<BookmarkPos>,
    /// The text after the position.
    #[serde(default)]
    pub front: String,
    /// The text before the position.
    #[serde(default)]
    pub rear: String,
    pub created: u64,
    pub modified: u64,
    /// Key description for the slot used by `pin.jump`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slot: Option<String>,
    /// Storing in the same slot deletes an unnamed pin. A named pin only loses its slot.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stored: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum MergeKey {
    Name(String),
    Slot(String),
}

impl Bookmark {
    fn merge_key(&self) -> MergeKey {
        match &self.slot {
            Some(slot) if self.stored => MergeKey::Slot(slot.clone()),
            _ => MergeKey::Name(self.name.clone()),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bookmarks {
    /// The bookmarks in insertion order, followed on merge by new entries in merge key order.
    #[serde(default)]
    pub bookmarks: Vec<Bookmark>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub removed: BTreeMap<String, u64>,
    /// Removal times include stored pins that were named.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub removed_slots: BTreeMap<String, u64>,
}

impl Bookmarks {
    pub fn get(&self, name: &str) -> Option<&Bookmark> {
        self.bookmarks.iter().find(|b| b.name == name)
    }

    /// Naming or moving a stored pin must also record removal under its old merge key.
    pub fn set(&mut self, bookmark: Bookmark) {
        let key = bookmark.merge_key();
        self.forget_removal(&key);
        let at = bookmark.modified;
        let replaced = match self.bookmarks.iter_mut().find(|b| b.name == bookmark.name) {
            Some(old) => Some(std::mem::replace(old, bookmark).merge_key()),
            None => {
                self.bookmarks.push(bookmark);
                None
            }
        };
        if let Some(old) = replaced.filter(|old| *old != key) {
            self.note_removal(old, at);
        }
    }

    pub fn remove(&mut self, name: &str, at: SystemTime) {
        // A replacement in the same second may carry a logical time ahead of the clock.
        let at = unix_seconds(at);
        let (key, at) = self.get(name).map_or_else(
            || (MergeKey::Name(name.to_owned()), at),
            |pin| (pin.merge_key(), at.max(pin.modified)),
        );
        self.bookmarks.retain(|b| b.name != name);
        self.note_removal(key, at);
    }

    fn note_removal(&mut self, key: MergeKey, at: u64) {
        let (removals, key) = match key {
            MergeKey::Name(name) => (&mut self.removed, name),
            MergeKey::Slot(slot) => (&mut self.removed_slots, slot),
        };
        let kept = removals.entry(key).or_insert(at);
        *kept = (*kept).max(at);
    }

    fn forget_removal(&mut self, key: &MergeKey) {
        match key {
            MergeKey::Name(name) => self.removed.remove(name),
            MergeKey::Slot(slot) => self.removed_slots.remove(slot),
        };
    }

    fn removals(&self) -> BTreeMap<MergeKey, u64> {
        let names = self
            .removed
            .iter()
            .map(|(n, at)| (MergeKey::Name(n.clone()), *at));
        let slots = self
            .removed_slots
            .iter()
            .map(|(s, at)| (MergeKey::Slot(s.clone()), *at));
        names.chain(slots).collect()
    }
}

impl DocSchema for Bookmarks {
    const FORMAT: &'static str = "ned.bookmarks";
    const VERSION: u32 = 2;

    fn merge(mine: Self, theirs: Self) -> Self {
        let now = unix_seconds(SystemTime::now());
        let mut merged = Self {
            bookmarks: Vec::new(),
            removed: merge_removals(mine.removed, theirs.removed, now),
            removed_slots: merge_removals(mine.removed_slots, theirs.removed_slots, now),
        };
        merged.bookmarks = merge_keyed(
            mine.bookmarks,
            theirs.bookmarks,
            &merged.removals(),
            Bookmark::merge_key,
            |b| b.modified,
            // Only stored pins in one slot need a tie-break. Compare name first, then content.
            |a, b| a.modified > b.modified || (a.modified == b.modified && a.stored && b.stored && a > b),
        );
        name_apart(&mut merged.bookmarks);
        merged
    }

    fn migrate(_: serde_json::Value, from: u32) -> Result<Self, StoreError> {
        Err(StoreError::corrupt(
            std::path::Path::new(""),
            format!("unsupported bookmarks version {from}"),
        ))
    }
}

/// Sort collisions by merge key so all instances assign the same suffixes.
/// Named pins keep their names ahead of stored pins.
fn name_apart(bookmarks: &mut [Bookmark]) {
    let mut by_name: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (i, b) in bookmarks.iter().enumerate() {
        by_name.entry(b.name.as_str()).or_default().push(i);
    }
    let mut renames: Vec<(usize, String)> = Vec::new();
    let mut taken: HashSet<String> = by_name.keys().map(|name| (*name).to_owned()).collect();
    for (name, mut pins) in by_name {
        if pins.len() < 2 {
            continue;
        }
        pins.sort_by_key(|&i| bookmarks[i].merge_key());
        for &i in &pins[1..] {
            let free = (2..)
                .map(|n| format!("{name}<{n}>"))
                .find(|candidate| !taken.contains(candidate))
                .unwrap_or_else(|| name.to_owned());
            taken.insert(free.clone());
            renames.push((i, free));
        }
    }
    for (i, name) in renames {
        bookmarks[i].name = name;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark(name: &str, modified: u64) -> Bookmark {
        Bookmark {
            name: name.to_owned(),
            kind: "file".to_owned(),
            path: PathBuf::from("/f"),
            pos: Some(BookmarkPos::default()),
            front: "fn main".to_owned(),
            rear: String::new(),
            created: 1,
            modified,
            slot: None,
            stored: false,
        }
    }

    #[test]
    fn version_2_keeps_its_names_and_writes_the_fields_only_when_set() {
        let mut slotted = mark("main.rs [a]", 2);
        slotted.slot = Some("a".to_owned());
        slotted.stored = true;
        let mut marks = Bookmarks::default();
        marks.set(slotted.clone());
        marks.set(mark("plain", 2));
        let json = serde_json::to_value(&marks).expect("encoded");
        assert_eq!(json["bookmarks"][0]["slot"], "a");
        assert_eq!(json["bookmarks"][0]["stored"], true);
        let plain = json["bookmarks"][1].as_object().expect("an object");
        assert!(
            !plain.contains_key("slot") && !plain.contains_key("stored"),
            "{plain:?}"
        );
        let read: Bookmarks = serde_json::from_value(json).expect("read");
        assert_eq!(
            read.bookmarks,
            [slotted, mark("plain", 2)],
            "a version-2 name is never split"
        );
    }

    fn stored(name: &str, slot: &str, path: &str, modified: u64) -> Bookmark {
        Bookmark {
            path: PathBuf::from(path),
            slot: Some(slot.to_owned()),
            stored: true,
            ..mark(name, modified)
        }
    }

    fn labels(marks: &Bookmarks) -> Vec<String> {
        let mut all: Vec<String> = marks
            .bookmarks
            .iter()
            .map(|b| match &b.slot {
                Some(slot) => format!("{} [{slot}]", b.name),
                None => b.name.clone(),
            })
            .collect();
        all.sort_unstable();
        all
    }

    #[test]
    fn a_stored_pin_deleted_in_one_slot_leaves_another_slots_pin_of_that_name() {
        let now = unix_seconds(SystemTime::now());
        let start = || {
            let mut marks = Bookmarks::default();
            marks.set(stored("a.txt", "a", "/p/a.txt", now - 100));
            marks
        };
        let mut mine = start();
        mine.remove("a.txt", SystemTime::now());
        mine.set(stored("b.txt", "a", "/p/b.txt", now));
        let mut theirs = start();
        theirs.set(stored("a.txt<2>", "c", "/p/a.txt", now - 50));
        let mut alone = Bookmarks::default();
        alone.set(stored("a.txt", "c", "/p/a.txt", now - 50));
        assert_eq!(
            labels(&Bookmarks::merge(mine.clone(), theirs)),
            ["a.txt<2> [c]", "b.txt [a]"]
        );
        assert_eq!(labels(&Bookmarks::merge(mine, alone)), ["a.txt [c]", "b.txt [a]"]);
    }

    #[test]
    fn the_same_name_slot_and_second_pick_the_same_destination_in_both_orders() {
        let mut a = Bookmarks::default();
        let mut b = Bookmarks::default();
        a.set(stored("mod.rs", "a", "/src/mod.rs", 1));
        b.set(stored("mod.rs", "a", "/tests/mod.rs", 1));
        let ab = Bookmarks::merge(a.clone(), b.clone());
        assert_eq!(ab.bookmarks.len(), 1);
        assert_eq!(ab, Bookmarks::merge(b, a));
    }

    #[test]
    fn a_stored_pin_renamed_in_one_instance_is_not_brought_back_by_the_other() {
        let now = unix_seconds(SystemTime::now());
        let mut mine = Bookmarks::default();
        mine.set(stored("a.txt", "a", "/p/a.txt", now - 100));
        let theirs = mine.clone();
        let named = Bookmark {
            name: "plan".to_owned(),
            stored: false,
            modified: now,
            ..mine.bookmarks[0].clone()
        };
        mine.remove("a.txt", SystemTime::now());
        mine.set(named);
        assert_eq!(labels(&Bookmarks::merge(mine, theirs)), ["plan [a]"]);
    }
}
