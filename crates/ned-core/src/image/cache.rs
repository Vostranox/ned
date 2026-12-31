// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! An LRU cache of decoded pictures by file, size and turn. The byte cap applies to ready entries.
//! Pictures still needed by windows stay cached even over the cap.
//! Keep pending and failed slots while wanted so redraws don't request the same decode again.
//! A cancelled decode may finish after its replacement, so only accept the pending ticket.

use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use ned_base::CancelToken;
use ned_display::ImageId;
use ned_display::image::bank;
use ned_platform::fs::Stat;
use rustc_hash::{FxHashMap, FxHashSet};

use super::decode::{Decoded, Sizing};
use super::next_id;
use crate::files::sync::FileStamp;

/// Inline pictures are refreshed independently of a buffer showing the same file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Stamp {
    Display(FileStamp),
    Buffer(ned_base::BufferId, ned_base::Version),
    Inline,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    pub path: Arc<Path>,
    pub stamp: Stamp,
    pub sizing: SizingKey,
    /// Quarter turns clockwise.
    pub turns: u8,
}

impl Key {
    /// A picker supplies the metadata before we read the picture.
    pub fn is_preview(&self) -> bool {
        matches!(self.stamp, Stamp::Display(s) if s.stat.is_some() && s.fingerprint.is_none())
    }

    pub fn same_picture(&self, other: &Key) -> bool {
        self.path == other.path && self.stamp == other.stamp && self.turns == other.turns
    }
}

/// Quantize the floating-point scale so it can be hashed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SizingKey {
    Fit(u32, u32),
    /// [`Sizing::Scale`] in thousandths.
    Scale(u32),
}

impl SizingKey {
    pub fn of(sizing: Sizing) -> SizingKey {
        match sizing {
            Sizing::Fit { width, height } => SizingKey::Fit(width, height),
            Sizing::Scale(factor) => SizingKey::Scale((factor.max(0.0) * 1000.0).round() as u32),
        }
    }

    pub fn sizing(self) -> Sizing {
        match self {
            SizingKey::Fit(width, height) => Sizing::Fit { width, height },
            SizingKey::Scale(permille) => Sizing::Scale(permille as f32 / 1000.0),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Ready {
    pub decoded: Arc<Decoded>,
    pub ids: Arc<[ImageId]>,
    inline_stamp: Option<InlineStamp>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum InlineStamp {
    // Stat equality omits the status change time.
    Metadata(Arc<Stat>, SystemTime),
    Fingerprint(u128),
}

impl InlineStamp {
    /// An in-place write can preserve the file ID, length and a rounded or restored mtime.
    pub(super) fn metadata(stat: Stat) -> Option<Self> {
        let changed = stat.entry_time?;
        let since = changed.duration_since(SystemTime::UNIX_EPOCH).ok()?;
        (since.subsec_nanos() != 0).then(|| Self::Metadata(Arc::new(stat), changed))
    }
}

#[derive(Debug)]
pub(crate) enum Outcome {
    /// Previews and inline pictures without a precise stamp also fingerprint the bytes.
    Decoded(Decoded, Option<u128>),
    Failed(String),
    Cancelled,
}

#[derive(Debug)]
pub(crate) enum Slot {
    Pending { ticket: u64, cancel: CancelToken },
    Ready(Ready),
    Failed(Arc<str>),
}

#[derive(Debug, Default)]
pub(crate) struct Cache {
    slots: FxHashMap<Key, (Slot, u64)>,
    /// Recheck after a render, even if the original read is still in flight.
    refresh: FxHashSet<Key>,
    /// A preview can find its pixels by metadata. A visit uses the full key directly.
    previews: FxHashMap<Key, Key>,
    bytes: u64,
    clock: u64,
    tickets: u64,
}

fn unregister(ready: &Ready) {
    for &id in ready.ids.iter() {
        bank().remove(id);
    }
}

impl Drop for Cache {
    fn drop(&mut self) {
        for (slot, _) in self.slots.values() {
            match slot {
                Slot::Ready(ready) => unregister(ready),
                Slot::Pending { cancel, .. } => cancel.cancel(),
                Slot::Failed(_) => {}
            }
        }
    }
}

impl Cache {
    /// A finished preview is stored under the same key as a visit to those bytes.
    pub fn display_key(&self, key: Key) -> Key {
        if key.is_preview()
            && let Some(full) = self.previews.get(&key)
        {
            return full.clone();
        }
        key
    }

    pub(super) fn reload_inline(&mut self, path: &Path) {
        self.forget(path, |key| key.stamp != Stamp::Inline);
    }

    pub(super) fn refresh_inline(&mut self, paths: &FxHashSet<&Path>) {
        self.slots.retain(|key, (slot, _)| {
            if key.stamp == Stamp::Inline && paths.contains(key.path.as_ref()) {
                if matches!(slot, Slot::Failed(_)) {
                    return false;
                }
                self.refresh.insert(key.clone());
            }
            true
        });
    }

    pub(super) fn inline_checks(&mut self) -> Vec<(Key, ImageId)> {
        let mut checks = Vec::new();
        self.refresh.retain(|key| match self.slots.get(key) {
            Some((Slot::Pending { .. }, _)) => true,
            Some((Slot::Ready(ready), _)) => {
                if let Some(&id) = ready.ids.first() {
                    checks.push((key.clone(), id));
                }
                false
            }
            _ => false,
        });
        checks
    }

    pub(super) fn checked_inline(&mut self, key: &Key, id: ImageId, now: Option<&InlineStamp>) {
        // A slow check must not remove a newer decode, even of the same path and size.
        if let Some(Slot::Ready(ready)) = self.peek(key)
            && ready.ids.first() == Some(&id)
        {
            if now.is_some() && ready.inline_stamp.as_ref() == now {
                return;
            }
            self.forget(&key.path, |k| k != key);
        }
    }

    pub fn get(&mut self, key: &Key) -> Option<&Slot> {
        self.clock += 1;
        let clock = self.clock;
        self.slots.get_mut(key).map(|(slot, used)| {
            *used = clock;
            &*slot
        })
    }

    /// The slot of `key`, without counting it as a use.
    pub fn peek(&self, key: &Key) -> Option<&Slot> {
        self.slots.get(key).map(|(slot, _)| slot)
    }

    pub fn begin(&mut self, key: Key, cancel: CancelToken) -> u64 {
        self.refresh.remove(&key);
        self.clock += 1;
        self.tickets += 1;
        let ticket = self.tickets;
        self.slots
            .insert(key, (Slot::Pending { ticket, cancel }, self.clock));
        ticket
    }

    /// Cancellation removes the slot so a window can request the same key again.
    pub(super) fn finish(
        &mut self,
        key: &Key,
        ticket: u64,
        outcome: Outcome,
        inline_stamp: Option<InlineStamp>,
    ) -> bool {
        let Some((slot, _)) = self.slots.get_mut(key) else {
            reap(outcome);
            return false;
        };
        if !matches!(slot, Slot::Pending { ticket: waited, .. } if *waited == ticket) {
            reap(outcome);
            return false;
        }
        // A render during this read may have seen a repaired file. Leave the rows in
        // place and let the next sync start one new read before reporting a failure.
        if matches!(outcome, Outcome::Failed(_)) && self.refresh.remove(key) {
            self.slots.remove(key);
            return true;
        }
        let slot = if let (Outcome::Decoded(_, Some(hash)), Stamp::Display(mut stamp)) = (&outcome, key.stamp)
        {
            stamp.fingerprint = Some(*hash);
            let full = Key {
                stamp: Stamp::Display(stamp),
                ..key.clone()
            };
            let Some(pending) = self.slots.remove(key) else {
                return false;
            };
            self.previews.insert(key.clone(), full.clone());
            // A visit can race the preview. Keep one set of frame ids.
            let (slot, _) = self.slots.entry(full).or_insert(pending);
            match slot {
                Slot::Ready(_) => {
                    reap(outcome);
                    return true;
                }
                Slot::Pending {
                    ticket: other,
                    cancel,
                } if *other != ticket => cancel.cancel(),
                _ => {}
            }
            slot
        } else {
            slot
        };
        *slot = match outcome {
            Outcome::Cancelled => {
                self.slots.remove(key);
                return false;
            }
            Outcome::Decoded(decoded, hash) => {
                self.bytes += decoded.bytes();
                let ids: Arc<[ImageId]> = decoded.frames.iter().map(|_| next_id()).collect();
                for (id, frame) in ids.iter().zip(&decoded.frames) {
                    bank().put(*id, Arc::clone(&frame.pixels));
                }
                Slot::Ready(Ready {
                    decoded: Arc::new(decoded),
                    ids,
                    inline_stamp: if key.stamp == Stamp::Inline {
                        inline_stamp.or_else(|| hash.map(InlineStamp::Fingerprint))
                    } else {
                        None
                    },
                })
            }
            Outcome::Failed(message) => Slot::Failed(Arc::from(message)),
        };
        true
    }

    /// Returns evicted frame IDs. Unwanted failures and pending decodes go even below the cap.
    pub fn trim(&mut self, wanted: &FxHashSet<Key>, cap: u64) -> Vec<ImageId> {
        self.slots.retain(|key, (slot, _)| match slot {
            Slot::Pending { cancel, .. } if !wanted.contains(key) => {
                cancel.cancel();
                false
            }
            Slot::Failed(_) => wanted.contains(key),
            _ => true,
        });
        let mut dropped = Vec::new();
        while self.bytes > cap {
            let oldest = self
                .slots
                .iter()
                .filter(|(key, (slot, _))| matches!(slot, Slot::Ready(_)) && !wanted.contains(*key))
                .min_by_key(|(_, (_, used))| *used)
                .map(|(key, _)| key.clone());
            let Some(key) = oldest else {
                break;
            };
            if let Some((Slot::Ready(ready), _)) = self.slots.remove(&key) {
                self.bytes = self.bytes.saturating_sub(ready.decoded.bytes());
                unregister(&ready);
                dropped.extend(ready.ids.iter().copied());
                // Freeing large pixel buffers can stall input for milliseconds.
                ned_base::defer_drop(ready);
            }
        }
        if !dropped.is_empty() {
            self.previews.retain(|_, full| self.slots.contains_key(full));
        }
        dropped
    }

    /// Drops entries for `path` unless `keep` asks for them. Returns whether any remain.
    pub fn forget(&mut self, path: &Path, keep: impl Fn(&Key) -> bool) -> bool {
        let mut left = false;
        let mut gone = Vec::new();
        for key in self.slots.keys() {
            if *key.path == *path {
                if keep(key) {
                    left = true;
                } else {
                    gone.push(key.clone());
                }
            }
        }
        for key in gone {
            match self.slots.remove(&key) {
                Some((Slot::Pending { cancel, .. }, _)) => cancel.cancel(),
                Some((Slot::Ready(ready), _)) => {
                    self.bytes = self.bytes.saturating_sub(ready.decoded.bytes());
                    unregister(&ready);
                    ned_base::defer_drop(ready);
                }
                _ => {}
            }
        }
        self.previews.retain(|_, full| self.slots.contains_key(full));
        left
    }

    #[cfg(test)]
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

fn reap(outcome: Outcome) {
    if let Outcome::Decoded(decoded, _) = outcome {
        ned_base::defer_drop(decoded);
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::time::Duration;

    use super::*;
    use crate::image::Pixels;
    use crate::image::decode::{Format, Frame, Info};

    fn key(name: &str) -> Key {
        Key {
            path: Arc::from(Path::new(name)),
            stamp: Stamp::Display(FileStamp::default()),
            sizing: SizingKey::Fit(10, 10),
            turns: 0,
        }
    }

    pub(in crate::image) fn picture(side: u32) -> Decoded {
        let pixels = Pixels {
            width: side,
            height: side,
            rgba: Arc::from(vec![0; (side * side * 4) as usize]),
        };
        Decoded {
            info: Info {
                format: Format::Png,
                width: side,
                height: side,
                frames: 1,
                more_frames: false,
            },
            shown: (side, side),
            frames: vec![Frame {
                pixels: Arc::new(pixels),
                delay: Duration::ZERO,
            }],
        }
    }

    #[test]
    fn coarse_timestamps_need_the_bytes_even_for_equal_length_rewrites() {
        use xxhash_rust::xxh3::xxh3_128;
        let old = br#"<svg width="20"/>"#;
        let new = br#"<svg width="30"/>"#;
        assert_eq!(old.len(), new.len());
        let stat = Stat {
            len: old.len() as u64,
            mtime: Some(SystemTime::UNIX_EPOCH),
            ..Stat::default()
        };
        assert!(InlineStamp::metadata(stat.clone()).is_none());
        let mut cache = Cache::default();
        let key = Key {
            stamp: Stamp::Inline,
            ..key("icon.svg")
        };
        let ticket = cache.begin(key.clone(), CancelToken::detached());
        assert!(cache.finish(
            &key,
            ticket,
            Outcome::Decoded(picture(1), Some(xxh3_128(old))),
            None
        ));
        let paths = [key.path.as_ref()].into_iter().collect();
        let mut checked = |bytes: &[u8]| {
            cache.refresh_inline(&paths);
            let (_, id) = cache.inline_checks().pop().unwrap();
            let stamp = InlineStamp::metadata(stat.clone())
                .unwrap_or_else(|| InlineStamp::Fingerprint(xxh3_128(bytes)));
            cache.checked_inline(&key, id, Some(&stamp));
            id
        };
        assert_eq!(checked(old), checked(new), "unchanged bytes kept the frame ID");
        assert!(cache.peek(&key).is_none(), "the rewrite invalidated the frame");
    }

    #[test]
    fn a_visit_reuses_only_the_preview_of_the_same_bytes() {
        let mut cache = Cache::default();
        let picture_key = |fingerprint| Key {
            stamp: Stamp::Display(FileStamp {
                stat: Some((std::time::SystemTime::UNIX_EPOCH, 42)),
                fingerprint,
            }),
            ..key("lake.png")
        };
        let preview = picture_key(None);
        let ticket = cache.begin(preview.clone(), CancelToken::detached());
        assert!(cache.finish(&preview, ticket, Outcome::Decoded(picture(4), Some(17)), None));
        let visit = picture_key(Some(17));
        assert_eq!(cache.display_key(preview.clone()), visit);
        assert!(matches!(cache.get(&visit), Some(Slot::Ready(_))));
        assert!(cache.get(&picture_key(Some(18))).is_none());
        cache.trim(&FxHashSet::default(), 0);
        assert_eq!(cache.display_key(preview.clone()), preview);
    }

    #[test]
    fn the_least_recently_used_pictures_go_first_but_never_a_shown_one() {
        let mut cache = Cache::default();
        for name in ["a", "b", "c"] {
            let ticket = cache.begin(key(name), CancelToken::detached());
            assert!(cache.finish(&key(name), ticket, Outcome::Decoded(picture(8), None), None));
        }
        assert_eq!(cache.bytes(), 3 * 256);
        cache.get(&key("a"));
        let wanted: FxHashSet<Key> = [key("b")].into_iter().collect();
        let dropped = cache.trim(&wanted, 256);
        assert_eq!(dropped.len(), 2, "c then a go, b stays");
        assert!(cache.get(&key("b")).is_some());
        assert!(cache.get(&key("a")).is_none() && cache.get(&key("c")).is_none());
        assert_eq!(cache.bytes(), 256);
    }

    #[test]
    fn dropping_a_cache_releases_only_its_pixels() {
        let make = || {
            let mut cache = Cache::default();
            let k = key("page");
            let ticket = cache.begin(k.clone(), CancelToken::detached());
            cache.finish(&k, ticket, Outcome::Decoded(picture(4), None), None);
            let Some(Slot::Ready(ready)) = cache.peek(&k) else {
                panic!()
            };
            let id = ready.ids[0];
            (cache, id)
        };
        let (first, a) = make();
        let (_second, b) = make();
        drop(first);
        assert!(bank().get(a).is_none());
        assert!(bank().get(b).is_some());
    }

    #[test]
    fn a_cancelled_decode_that_ends_late_leaves_the_newer_one_its_slot() {
        let mut cache = Cache::default();
        let wanted: FxHashSet<Key> = [key("a")].into_iter().collect();
        let old = cache.begin(key("a"), CancelToken::detached());
        cache.trim(&FxHashSet::default(), 0);
        let new = cache.begin(key("a"), CancelToken::detached());
        assert!(!cache.finish(&key("a"), old, Outcome::Cancelled, None));
        assert!(
            matches!(cache.get(&key("a")), Some(Slot::Pending { ticket, .. }) if *ticket == new),
            "the old decode's end leaves the slot waiting for the new one"
        );
        assert!(!cache.finish(&key("a"), old, Outcome::Failed("stale".to_owned()), None));
        assert!(cache.finish(&key("a"), new, Outcome::Decoded(picture(2), None), None));
        assert!(matches!(cache.get(&key("a")), Some(Slot::Ready(_))));
        cache.trim(&wanted, 0);
        assert!(
            matches!(cache.get(&key("a")), Some(Slot::Ready(_))),
            "the shown picture stays"
        );

        let ticket = cache.begin(key("b"), CancelToken::detached());
        assert!(!cache.finish(&key("b"), ticket, Outcome::Cancelled, None));
        assert!(
            cache.get(&key("b")).is_none(),
            "a cancelled decode leaves no failure behind: the key is asked for again"
        );
    }
}
