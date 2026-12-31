// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;

use ned_base::{BufferId, Pos, ServerId, Version};
use ned_text::{Assoc, ChangeLog, ChangeSet};
use rustc_hash::FxHashSet;

use crate::registry::{RegisterError, Registrar};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    Hint,
    Info,
    Warning,
    Error,
}

impl Severity {
    pub fn name(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Info => "info",
            Severity::Hint => "hint",
        }
    }

    pub fn named(name: &str) -> Option<Severity> {
        match name {
            "error" => Some(Severity::Error),
            "warning" => Some(Severity::Warning),
            "info" => Some(Severity::Info),
            "hint" => Some(Severity::Hint),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LspReport {
    Push,
    Pull,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DiagSource {
    Lsp(ServerId, LspReport),
    /// A command checker or script, by name.
    Checker(Arc<str>),
    Compile,
}

bitflags::bitflags! {
    /// Language server tags (`DiagnosticTag`) and the checker's stale flag.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
    pub struct DiagTags: u8 {
        /// Unused or unnecessary code, drawn faded.
        const UNNECESSARY = 1;
        /// Deprecated code, struck through.
        const DEPRECATED = 1 << 1;
        /// The checker failed to verify this finding on its latest run.
        const STALE = 1 << 2;
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Diagnostic {
    /// The affected range in UTF-8 bytes.
    pub range: Range<Pos>,
    pub severity: Severity,
    pub message: Arc<str>,
    pub source: Arc<str>,
    pub code: Option<Arc<str>>,
    pub tags: DiagTags,
    /// The server report and original index, stable as edits move the diagnostic.
    pub item: Option<(LspReport, u32)>,
}

impl Diagnostic {
    /// Identity for display, independent of the server's original item.
    pub fn content(&self) -> impl Eq + std::hash::Hash + '_ {
        (
            &self.range,
            self.severity,
            &self.message,
            &self.source,
            &self.code,
            self.tags,
        )
    }

    pub fn new(range: Range<Pos>, severity: Severity, message: &str, source: &str) -> Diagnostic {
        Diagnostic {
            range,
            severity,
            message: Arc::from(message),
            source: Arc::from(source),
            code: None,
            tags: DiagTags::empty(),
            item: None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiagSnapshot {
    /// Bumped when the store rebuilds or remaps a merged entry.
    pub version: u64,
    /// Per buffer, sorted by id: the diagnostics of all sources, sorted by position.
    pub buffers: Box<[(BufferId, Arc<[Diagnostic]>)]>,
}

impl DiagSnapshot {
    pub fn of(&self, b: BufferId) -> &[Diagnostic] {
        self.buffers
            .binary_search_by(|(id, _)| id.cmp(&b))
            .map_or(&[], |i| &self.buffers[i].1)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Counts {
    pub errors: u32,
    pub warnings: u32,
    /// Infos and hints.
    pub infos: u32,
}

impl Counts {
    pub fn of(diags: &[Diagnostic]) -> Counts {
        diags.iter().fold(Counts::default(), |mut counts, d| {
            match d.severity {
                Severity::Error => counts.errors += 1,
                Severity::Warning => counts.warnings += 1,
                Severity::Info | Severity::Hint => counts.infos += 1,
            }
            counts
        })
    }

    pub fn is_zero(&self) -> bool {
        self.errors == 0 && self.warnings == 0 && self.infos == 0
    }
}

#[derive(Clone, Debug)]
struct SourceSet {
    /// `None` includes uncommitted edits. Follow subsequent changes until remapped to a version.
    at: Option<Version>,
    /// The snapshot's version when it was stored, which tells it from its source's other sets.
    stored: u64,
    set: Arc<[Diagnostic]>,
}

pub(crate) type SetRanges = Vec<(u64, Vec<Range<Pos>>)>;

fn pushed_for<'a>(sources: &'a BTreeMap<DiagSource, SourceSet>, src: &DiagSource) -> Option<&'a SourceSet> {
    let DiagSource::Lsp(id, LspReport::Pull) = src else {
        return None;
    };
    sources.get(&DiagSource::Lsp(*id, LspReport::Push))
}

#[derive(Clone, Debug, Default)]
pub struct DiagnosticsStore {
    sets: BTreeMap<BufferId, BTreeMap<DiagSource, SourceSet>>,
    counts: BTreeMap<BufferId, Counts>,
    claims: BTreeMap<BufferId, DiagSource>,
    snapshot: Arc<DiagSnapshot>,
}

impl DiagnosticsStore {
    /// Flush pending edits before storing an unversioned set. Snapshots share unchanged buffers.
    pub fn replace(&mut self, b: BufferId, src: DiagSource, at: Option<Version>, set: Vec<Diagnostic>) {
        if set.is_empty() {
            if let Some(sources) = self.sets.get_mut(&b) {
                sources.remove(&src);
                if sources.is_empty() {
                    self.sets.remove(&b);
                }
            }
        } else {
            let stored = self.snapshot.version;
            let set = Arc::from(set);
            self.sets
                .entry(b)
                .or_default()
                .insert(src, SourceSet { at, stored, set });
        }
        self.rebuild(b);
    }

    pub fn snapshot(&self) -> Arc<DiagSnapshot> {
        Arc::clone(&self.snapshot)
    }

    pub(crate) fn unmerged(&self, b: BufferId) -> Vec<Arc<[Diagnostic]>> {
        self.sets
            .get(&b)
            .into_iter()
            .flat_map(BTreeMap::values)
            .map(|s| Arc::clone(&s.set))
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.sets.is_empty()
    }

    pub fn buffers(&self) -> impl Iterator<Item = BufferId> + '_ {
        self.sets.keys().copied()
    }

    pub fn sources(&self, b: BufferId) -> impl Iterator<Item = &DiagSource> + '_ {
        self.sets.get(&b).into_iter().flat_map(BTreeMap::keys)
    }

    pub fn counts(&self, b: BufferId) -> Counts {
        self.counts.get(&b).copied().unwrap_or_default()
    }

    /// Clearing diagnostics preserves the claim.
    pub fn clear_buffer(&mut self, b: BufferId) {
        if self.sets.remove(&b).is_some() {
            self.rebuild(b);
        }
    }

    pub fn mark_stale(&mut self, b: BufferId, src: &DiagSource) -> bool {
        if let Some(source) = self.sets.get_mut(&b).and_then(|sets| sets.get_mut(src)) {
            for diagnostic in Arc::make_mut(&mut source.set) {
                diagnostic.tags.insert(DiagTags::STALE);
            }
            self.rebuild(b);
            return true;
        }
        false
    }

    pub fn clear_source(&mut self, src: &DiagSource) {
        let holding: Vec<BufferId> = self
            .sets
            .iter()
            .filter(|(_, sources)| sources.contains_key(src))
            .map(|(b, _)| *b)
            .collect();
        for b in holding {
            self.replace(b, src.clone(), None, Vec::new());
        }
    }

    /// Command checkers defer to the source that claims the buffer.
    pub fn claim(&mut self, b: BufferId, src: DiagSource) {
        self.claims.insert(b, src);
    }

    pub fn release(&mut self, b: BufferId) {
        self.claims.remove(&b);
    }

    pub fn claimed(&self, b: BufferId) -> Option<&DiagSource> {
        self.claims.get(&b)
    }

    pub fn behind(&self, b: BufferId, now: Version) -> bool {
        self.sets
            .get(&b)
            .is_some_and(|sources| sources.values().any(|s| s.at != Some(now)))
    }

    pub(crate) fn follows(&self, b: BufferId) -> bool {
        self.sets
            .get(&b)
            .is_some_and(|sources| sources.values().any(|s| s.at.is_none()))
    }

    pub(crate) fn following(&self, b: BufferId) -> SetRanges {
        let sources = self.sets.get(&b).into_iter().flat_map(BTreeMap::values);
        sources
            .filter(|s| s.at.is_none())
            .map(|s| (s.stored, s.set.iter().map(|d| d.range.clone()).collect()))
            .collect()
    }

    /// Rollback must leave sets published since the checkpoint alone.
    pub(crate) fn put_back(&mut self, b: BufferId, ranges: &SetRanges) {
        let Some(sources) = self.sets.get_mut(&b) else {
            return;
        };
        let mut moved = false;
        for source in sources.values_mut() {
            let Some((_, ranges)) = ranges.iter().find(|(stored, _)| *stored == source.stored) else {
                continue;
            };
            for (d, range) in Arc::make_mut(&mut source.set).iter_mut().zip(ranges) {
                d.range.clone_from(range);
            }
            moved = true;
        }
        if moved {
            self.rebuild(b);
        }
    }

    pub(crate) fn follow(&mut self, b: BufferId, changes: &ChangeSet) {
        let Some(sources) = self.sets.get_mut(&b) else {
            return;
        };
        let mut moved = false;
        for source in sources.values_mut().filter(|s| s.at.is_none()) {
            map_set(Arc::make_mut(&mut source.set), changes);
            moved = true;
        }
        if moved {
            self.rebuild(b);
        }
    }

    /// Drop sets older than the log. When push and pull coexist, edits can bring
    /// two reports to the same range, so check for duplicates again.
    pub fn remap(&mut self, b: BufferId, now: Version, log: &ChangeLog) {
        let Some(sources) = self.sets.get_mut(&b) else {
            return;
        };
        let mut ats = sources.values().map(|s| s.at);
        let first = ats.next().flatten();
        if let Some(from) = first.filter(|&v| v != now && ats.all(|at| at == Some(v)))
            && !sources.keys().any(|s| pushed_for(sources, s).is_some())
            && let Some(changes) = log.since(from)
        {
            for source in sources.values_mut() {
                map_set(Arc::make_mut(&mut source.set), &changes);
                source.at = Some(now);
            }
            self.remap_merged(b, &changes);
            return;
        }
        let mut moved = false;
        let mut since: Vec<(Version, Option<ChangeSet>)> = Vec::new();
        sources.retain(|_, source| match source.at {
            Some(v) if v == now => true,
            None => {
                source.at = Some(now);
                true
            }
            Some(v) => {
                moved = true;
                let changes = match since.iter().position(|(from, _)| *from == v) {
                    Some(i) => &since[i].1,
                    None => {
                        since.push((v, log.since(v)));
                        &since[since.len() - 1].1
                    }
                };
                let Some(changes) = changes else {
                    return false;
                };
                map_set(Arc::make_mut(&mut source.set), changes);
                source.at = Some(now);
                true
            }
        });
        if sources.is_empty() {
            self.sets.remove(&b);
        }
        if moved {
            self.rebuild(b);
        }
    }

    fn remap_merged(&mut self, b: BufferId, changes: &ChangeSet) {
        let mut buffers = self.snapshot.buffers.to_vec();
        let Ok(i) = buffers.binary_search_by(|(id, _)| id.cmp(&b)) else {
            self.rebuild(b);
            return;
        };
        let mut merged = buffers[i].1.to_vec();
        map_set(&mut merged, changes);
        if !merged.is_sorted_by_key(|d| (d.range.start, d.range.end)) {
            merged.sort_by_key(|d| (d.range.start, d.range.end));
        }
        buffers[i].1 = Arc::from(merged);
        self.snapshot = Arc::new(DiagSnapshot {
            version: self.snapshot.version + 1,
            buffers: buffers.into(),
        });
    }

    fn rebuild(&mut self, b: BufferId) {
        let mut buffers = self.snapshot.buffers.to_vec();
        let slot = buffers.binary_search_by(|(id, _)| id.cmp(&b));
        let merged = self.merged(b);
        match &merged {
            Some(merged) => self.counts.insert(b, Counts::of(merged)),
            None => self.counts.remove(&b),
        };
        match (slot, merged) {
            (Ok(i), Some(merged)) => buffers[i].1 = merged,
            (Ok(i), None) => {
                buffers.remove(i);
            }
            (Err(i), Some(merged)) => buffers.insert(i, (b, merged)),
            (Err(_), None) => {}
        }
        self.snapshot = Arc::new(DiagSnapshot {
            version: self.snapshot.version + 1,
            buffers: buffers.into(),
        });
    }

    fn merged(&self, b: BufferId) -> Option<Arc<[Diagnostic]>> {
        let sources = self.sets.get(&b)?;
        let mut diags = Vec::new();
        for (source, set) in sources {
            // Keep both originals so clearing either report reveals the other one's item.
            if let Some(push) = pushed_for(sources, source) {
                let pushed: FxHashSet<_> = push.set.iter().map(Diagnostic::content).collect();
                diags.extend(set.set.iter().filter(|d| !pushed.contains(&d.content())).cloned());
            } else {
                diags.extend_from_slice(&set.set);
            }
        }
        diags.sort_by_key(|d| (d.range.start, d.range.end));
        Some(Arc::from(diags))
    }
}

/// Exclude insertions at either edge. Starts stay ordered, but ranges whose starts
/// collapse together may need sorting by end.
pub fn map_set(set: &mut [Diagnostic], changes: &ChangeSet) {
    for d in set {
        let start = changes.map(d.range.start, Assoc::After);
        let end = changes.map(d.range.end, Assoc::Before).max(start);
        d.range = start..end;
    }
}

pub(crate) fn install(_reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use slotmap::SlotMap;

    use super::*;

    fn diag(at: Pos, message: &str) -> Diagnostic {
        Diagnostic::new(at..at + 1, Severity::Error, message, "test")
    }

    fn insert(len: usize, at: Pos, text: &str) -> Arc<ChangeSet> {
        let mut b = ChangeSet::builder(len);
        b.insert(at, text);
        Arc::new(b.build())
    }

    #[test]
    fn equal_reports_show_once_and_keep_the_surviving_item() {
        let mut store = DiagnosticsStore::default();
        let b = BufferId::default();
        let source = |report| DiagSource::Lsp(ServerId::default(), report);
        for (report, index) in [(LspReport::Push, 2), (LspReport::Pull, 0)] {
            let mut error = diag(1, "moved value");
            error.item = Some((report, index));
            store.replace(b, source(report), None, vec![error]);
        }
        assert_eq!(store.counts(b).errors, 1);
        store.replace(b, source(LspReport::Pull), None, Vec::new());
        assert_eq!(store.snapshot().of(b)[0].item, Some((LspReport::Push, 2)));
    }

    #[test]
    fn stale_sets_are_mapped_through_the_log_and_dropped_beyond_it() {
        let mut ids: SlotMap<BufferId, ()> = SlotMap::with_key();
        let a = ids.insert(());
        let mut log = ChangeLog::new();
        log.record(Version(2), insert(10, 0, "ab"));
        log.record(Version(3), insert(12, 12, "!"));
        let mut store = DiagnosticsStore::default();
        store.replace(a, DiagSource::Compile, Some(Version(1)), vec![diag(4, "moved")]);
        store.replace(
            a,
            DiagSource::Checker("lint".into()),
            None,
            vec![diag(0, "stamped")],
        );
        assert!(store.behind(a, Version(3)));
        store.remap(a, Version(3), &log);
        assert!(!store.behind(a, Version(3)));
        let snap = store.snapshot();
        let ranges: Vec<_> = snap
            .of(a)
            .iter()
            .map(|d| (d.range.clone(), &*d.message))
            .collect();
        assert_eq!(ranges, [(0..1, "stamped"), (6..7, "moved")]);
        store.replace(a, DiagSource::Compile, Some(Version(0)), vec![diag(1, "too old")]);
        store.remap(a, Version(3), &log);
        let messages: Vec<_> = store.snapshot().of(a).iter().map(|d| d.message.clone()).collect();
        assert_eq!(messages, [Arc::from("stamped")], "older than the log: dropped");
    }

    #[test]
    fn only_a_set_of_the_text_as_it_stands_follows_an_edit_before_its_commit() {
        let mut ids: SlotMap<BufferId, ()> = SlotMap::with_key();
        let a = ids.insert(());
        let edit = insert(10, 0, "ab");
        let mut log = ChangeLog::new();
        log.record(Version(2), Arc::clone(&edit));
        let mut store = DiagnosticsStore::default();
        store.replace(a, DiagSource::Compile, Some(Version(1)), vec![diag(4, "of 1")]);
        store.replace(
            a,
            DiagSource::Checker("lint".into()),
            None,
            vec![diag(0, "uncommitted")],
        );
        let ranges = |store: &DiagnosticsStore| -> Vec<Range<Pos>> {
            store.snapshot().of(a).iter().map(|d| d.range.clone()).collect()
        };
        store.follow(a, &edit);
        assert_eq!(ranges(&store), [2..3, 4..5]);
        store.remap(a, Version(2), &log);
        assert_eq!(ranges(&store), [2..3, 6..7], "each set moved once");
    }

    #[test]
    fn a_remap_of_sets_of_one_version_matches_a_merge() {
        let mut ids: SlotMap<BufferId, ()> = SlotMap::with_key();
        let a = ids.insert(());
        let mut log = ChangeLog::new();
        let mut cut = ChangeSet::builder(20);
        cut.delete(0..6);
        log.record(Version(2), Arc::new(cut.build()));
        let mut store = DiagnosticsStore::default();
        let outer = Diagnostic::new(0..10, Severity::Warning, "outer", "test");
        store.replace(
            a,
            DiagSource::Compile,
            Some(Version(1)),
            vec![outer, diag(12, "late")],
        );
        store.replace(
            a,
            DiagSource::Checker("lint".into()),
            Some(Version(1)),
            vec![diag(5, "inner")],
        );
        let counts = store.counts(a);
        store.remap(a, Version(2), &log);
        let ranges: Vec<_> = store
            .snapshot()
            .of(a)
            .iter()
            .map(|d| (d.range.clone(), d.message.to_string()))
            .collect();
        assert_eq!(
            ranges,
            [
                (0..0, String::from("inner")),
                (0..4, String::from("outer")),
                (6..7, String::from("late"))
            ],
            "the deletion collapsed `inner` before `outer`: sorted again"
        );
        assert_eq!(store.counts(a), counts);
        assert!(!store.behind(a, Version(2)));
    }
}
