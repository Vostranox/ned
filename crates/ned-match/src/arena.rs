// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Chunks are the unit of parallel matching and cancellation. Snapshots share sealed chunks.
//! Display order groups chunks by bucket, smallest first, preserving arrival order until sorting.

use std::sync::{Arc, OnceLock};

use rustc_hash::FxHashMap;

/// Aim for regexp scans under 1 ms per chunk so cancellation stays responsive.
pub const CHUNK_ITEMS: usize = 4096;

/// Long lines can fill a chunk early. The last item may exceed this threshold.
pub const CHUNK_BYTES: usize = 512 * 1024;

pub const MAX_ITEM_BYTES: usize = 16 * 1024 * 1024;

const SMALL_CHUNK: usize = CHUNK_ITEMS / 8;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ItemKind<'a> {
    #[default]
    Text,
    /// Name matches precede matches that need the full path.
    Path,
    /// Keep a source's path-only match in that group even if the query matches its name.
    PathMatched,
    /// Search `dir/name` but display and compare just the name for exact matches.
    InDir(&'a str),
    /// Matches after the prefix precede those that need it. Exact comparisons ignore the prefix.
    /// An invalid byte boundary leaves the item as plain text.
    Prefixed(u8),
}

/// Trailing slashes stay with the name.
pub fn name_start(path: &str) -> usize {
    path.trim_end_matches('/').rfind('/').map_or(0, |k| k + 1)
}

/// Byte offset of the name. With `PREFIXED`, the item's own text also starts there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Split(u32);

// Clipping can leave an empty name just past the last byte.
const _: () = assert!(MAX_ITEM_BYTES <= Split::NAME as usize);

impl Split {
    const NAME: u32 = (1 << 25) - 1;
    const PREFIXED: u32 = 1 << 25;
    const BY_PATH: u32 = 1 << 26;

    fn path(name: usize, by_path: bool) -> Split {
        let flag = if by_path { Self::BY_PATH } else { 0 };
        Split(index(name).min(Self::NAME) | flag)
    }

    fn prefixed(own: usize) -> Split {
        Split(index(own).min(Self::NAME) | Self::PREFIXED)
    }

    fn name(self) -> usize {
        (self.0 & Self::NAME) as usize
    }

    fn own(self) -> usize {
        if self.0 & Self::PREFIXED == 0 {
            0
        } else {
            self.name()
        }
    }

    fn by_path(self) -> bool {
        self.0 & Self::BY_PATH != 0
    }

    fn within(self, len: usize) -> Split {
        Split(self.0 & !Self::NAME | index(self.name().min(len)))
    }
}

/// Line feeds separate items in the arena, so an embedded line feed becomes a space for both
/// matching and display.
#[derive(Debug, Default)]
pub struct ItemBatch {
    pieces: Vec<ChunkBuf>,
    bucket: u32,
    annotations: Annotations,
}

/// Annotations keyed by item position within the batch.
type Annotations = Vec<(u32, Box<str>)>;

impl ItemBatch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn in_bucket(bucket: u32) -> Self {
        Self {
            bucket,
            ..Self::default()
        }
    }

    pub fn push(&mut self, item: &str) {
        self.push_as(item, ItemKind::Text);
    }

    pub fn push_as(&mut self, item: &str, kind: ItemKind<'_>) {
        match self.pieces.last_mut() {
            Some(piece) if !piece.is_full() => piece.push_as(item, kind),
            _ => {
                let mut piece = ChunkBuf::default();
                piece.push_as(item, kind);
                self.pieces.push(piece);
            }
        }
    }

    /// Only `&` components match the annotation.
    pub fn push_annotated(&mut self, item: &str, kind: ItemKind<'_>, annotation: &str) {
        let at = index(self.len());
        self.push_as(item, kind);
        self.annotations.push((at, Box::from(annotation)));
    }

    pub fn len(&self) -> usize {
        self.pieces.iter().map(ChunkBuf::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.pieces.iter().all(|piece| piece.len() == 0)
    }

    pub fn bucket(&self) -> u32 {
        self.bucket
    }

    fn into_parts(self) -> (u32, Vec<ChunkBuf>, Annotations) {
        (self.bucket, self.pieces, self.annotations)
    }
}

impl<S: AsRef<str>> Extend<S> for ItemBatch {
    fn extend<I: IntoIterator<Item = S>>(&mut self, items: I) {
        for item in items {
            self.push(item.as_ref());
        }
    }
}

impl<S: AsRef<str>> FromIterator<S> for ItemBatch {
    fn from_iter<I: IntoIterator<Item = S>>(items: I) -> Self {
        let mut batch = Self::new();
        batch.extend(items);
        batch
    }
}

#[derive(Debug)]
struct ChunkBuf {
    text: String,
    starts: Vec<u32>,
    ids: Vec<u32>,
    /// Empty until an item needs a non-default split, then one entry per item.
    splits: Vec<Split>,
    /// The local indices, ascending, of items whose stored text is not the one pushed ([`Chunk::altered`]).
    altered: Vec<u32>,
}

impl Default for ChunkBuf {
    fn default() -> Self {
        Self {
            text: String::new(),
            starts: vec![0],
            ids: Vec::new(),
            splits: Vec::new(),
            altered: Vec::new(),
        }
    }
}

impl ChunkBuf {
    fn len(&self) -> usize {
        self.starts.len() - 1
    }

    fn is_full(&self) -> bool {
        self.len() >= CHUNK_ITEMS || self.text.len() >= CHUNK_BYTES
    }

    /// Batch items get their ids later, in [`ChunkBuf::number`].
    fn push_as(&mut self, item: &str, kind: ItemKind<'_>) {
        let split = match kind {
            ItemKind::Text => {
                self.push_plain(item);
                if !self.splits.is_empty() {
                    self.splits.resize(self.len(), Split::default());
                }
                return;
            }
            ItemKind::Path | ItemKind::PathMatched => {
                Split::path(name_start(item), kind == ItemKind::PathMatched)
            }
            ItemKind::InDir("") => Split::default(),
            ItemKind::InDir(dir) => {
                let dir = dir.strip_suffix('/').unwrap_or(dir);
                self.push_text(&format!("{dir}/{item}"), Split::prefixed(dir.len() + 1));
                return;
            }
            ItemKind::Prefixed(bytes) if item.is_char_boundary(usize::from(bytes)) => {
                Split::prefixed(usize::from(bytes))
            }
            ItemKind::Prefixed(_) => Split::default(),
        };
        self.push_text(item, split);
    }

    fn push_text(&mut self, item: &str, split: Split) {
        let len = self.push_plain(item);
        if split != Split::default() || !self.splits.is_empty() {
            self.splits.resize(self.len() - 1, Split::default());
            self.splits.push(split.within(len));
        }
    }

    /// The caller maintains the splits.
    #[inline]
    fn push_plain(&mut self, item: &str) -> usize {
        let clipped = clip(item);
        if clipped.len() < item.len() || clipped.contains('\n') {
            self.altered.push(index(self.len()));
        }
        let item = clipped;
        if item.contains('\n') {
            self.text
                .extend(item.chars().map(|c| if c == '\n' { ' ' } else { c }));
        } else {
            self.text.push_str(item);
        }
        self.text.push('\n');
        self.starts.push(index(self.text.len()));
        item.len()
    }

    fn push_id(&mut self, item: &str, split: Split, id: u32) {
        self.push_text(item, split);
        self.ids.push(id);
    }

    fn push_text_id(&mut self, item: &str, id: u32) {
        debug_assert!(self.splits.is_empty());
        self.push_plain(item);
        self.ids.push(id);
    }

    /// Preserve the altered flag because the stored text no longer shows the alteration.
    fn push_stored(&mut self, chunk: &Chunk, i: usize) {
        self.push_id(chunk.item(i), chunk.split(i), chunk.id(i));
        self.keep_altered(chunk.altered(i));
    }

    fn keep_altered(&mut self, altered: bool) {
        if altered {
            self.altered.push(index(self.len() - 1));
        }
    }

    fn number(&mut self, first: u32) {
        let count = index(self.len());
        self.ids.clear();
        self.ids.extend((0..count).map(|k| first.wrapping_add(k)));
    }

    /// Copy a sealed chunk so it can be extended while snapshots still use the original.
    fn reopen(chunk: &Chunk) -> Self {
        Self {
            text: chunk.text.to_string(),
            starts: chunk.starts.to_vec(),
            ids: chunk.ids.to_vec(),
            splits: chunk
                .paths
                .as_ref()
                .map_or_else(Vec::new, |paths| paths.splits.to_vec()),
            altered: chunk.altered.to_vec(),
        }
    }

    fn fits(&self, other: &ChunkBuf) -> bool {
        self.len() + other.len() <= CHUNK_ITEMS && self.text.len() + other.text.len() <= CHUNK_BYTES
    }

    fn append(&mut self, other: ChunkBuf) {
        if self.splits.is_empty() && !other.splits.is_empty() {
            self.splits.resize(self.len(), Split::default());
        }
        if other.splits.is_empty() {
            if !self.splits.is_empty() {
                self.splits.resize(self.len() + other.len(), Split::default());
            }
        } else {
            self.splits.extend(other.splits);
        }
        let base = index(self.len());
        self.altered.extend(other.altered.iter().map(|i| i + base));
        let base_bytes = index(self.text.len());
        self.text.push_str(&other.text);
        self.starts
            .extend(other.starts[1..].iter().map(|start| start + base_bytes));
        self.ids.extend(other.ids);
    }

    fn seal(self, bucket: u32) -> Chunk {
        let paths = (!self.splits.is_empty()).then(|| Box::new(Paths::of(&self)));
        let mut chunk = Chunk::of_text(self.text, self.starts, self.ids, bucket);
        chunk.paths = paths;
        chunk.altered = self.altered.into_boxed_slice();
        chunk
    }
}

#[derive(Debug)]
struct Paths {
    splits: Box<[Split]>,
    /// A searchable prefix can run straight into the first word of a name.
    word_prefix: bool,
    /// Local indices marked [`ItemKind::PathMatched`], in ascending order.
    by_path: Box<[u32]>,
    names: OnceLock<Chunk>,
}

impl Paths {
    fn of(buf: &ChunkBuf) -> Paths {
        let word_prefix = buf.splits.iter().enumerate().any(|(i, split)| {
            let own = split.own();
            own > 0
                && buf.text[..buf.starts[i] as usize + own]
                    .chars()
                    .next_back()
                    .is_some_and(crate::matchers::initialism::is_word)
        });
        let by_path = (0..buf.splits.len())
            .filter(|&i| buf.splits[i].by_path())
            .map(index)
            .collect();
        Paths {
            word_prefix,
            splits: buf.splits.clone().into_boxed_slice(),
            by_path,
            names: OnceLock::new(),
        }
    }

    /// Keep the original chunk's local indices so name and path matches can be combined.
    fn names_of(&self, chunk: &Chunk) -> Chunk {
        let mut text = String::with_capacity(chunk.text.len() / 2);
        let mut starts = Vec::with_capacity(chunk.len() + 1);
        starts.push(0);
        for (i, split) in self.splits.iter().enumerate() {
            text.push_str(&chunk.item(i)[split.name()..]);
            text.push('\n');
            starts.push(index(text.len()));
        }
        // Names are matched, never shown: their chunk needs no ids.
        Chunk::of_text(text, starts, Vec::new(), 0)
    }
}

/// Offsets fit in `u32` even if the last item adds [`MAX_ITEM_BYTES`] and a line feed
/// beyond [`CHUNK_BYTES`].
pub(crate) fn index(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

pub(crate) fn clip(item: &str) -> &str {
    if item.len() <= MAX_ITEM_BYTES {
        return item;
    }
    let mut end = MAX_ITEM_BYTES;
    while !item.is_char_boundary(end) {
        end -= 1;
    }
    &item[..end]
}

#[derive(Debug)]
pub(crate) struct Chunk {
    /// Every item ends in a line feed, including the last.
    text: Box<str>,
    /// The ASCII-lowercased shadow. Without uppercase ASCII the text is its own shadow.
    lower: Option<Box<[u8]>>,
    /// `len + 1` offsets: item `i` is `text[starts[i] .. starts[i + 1] - 1]`.
    starts: Box<[u32]>,
    ids: Box<[u32]>,
    bucket: u32,
    paths: Option<Box<Paths>>,
    /// The local indices, ascending, of items stored clipped or with their line feeds as spaces.
    altered: Box<[u32]>,
}

impl Chunk {
    fn of_text(text: String, starts: Vec<u32>, ids: Vec<u32>, bucket: u32) -> Chunk {
        let lower = text
            .bytes()
            .any(|b| b.is_ascii_uppercase())
            .then(|| text.to_ascii_lowercase().into_bytes().into_boxed_slice());
        Chunk {
            text: text.into_boxed_str(),
            lower,
            starts: starts.into_boxed_slice(),
            ids: ids.into_boxed_slice(),
            bucket,
            paths: None,
            altered: Box::default(),
        }
    }

    pub(crate) fn build<'a>(items: impl IntoIterator<Item = &'a str>) -> Vec<Chunk> {
        let mut chunks = Vec::new();
        let mut buf = ChunkBuf::default();
        let mut next = 0u32;
        for item in items {
            if buf.is_full() {
                chunks.push(std::mem::take(&mut buf).seal(0));
            }
            buf.push_text_id(item, next);
            next = next.wrapping_add(1);
        }
        if buf.len() > 0 {
            chunks.push(buf.seal(0));
        }
        chunks
    }

    pub(crate) fn len(&self) -> usize {
        self.starts.len() - 1
    }

    pub(crate) fn item(&self, i: usize) -> &str {
        &self.text[self.starts[i] as usize..self.starts[i + 1] as usize - 1]
    }

    /// The own text of item `i` is [`Chunk::item`] without the searchable prefix for
    /// [`ItemKind::InDir`] or [`ItemKind::Prefixed`].
    pub(crate) fn own(&self, i: usize) -> &str {
        &self.item(i)[self.split(i).own()..]
    }

    #[inline]
    pub(crate) fn item_len(&self, i: usize) -> usize {
        (self.starts[i + 1] - self.starts[i]) as usize - 1
    }

    #[inline]
    pub(crate) fn own_len(&self, i: usize) -> usize {
        self.item_len(i) - self.split(i).own()
    }

    /// Clipping or replacing a line feed disqualifies an item from exact matches.
    pub(crate) fn altered(&self, i: usize) -> bool {
        !self.altered.is_empty() && self.altered.binary_search(&index(i)).is_ok()
    }

    #[inline]
    pub(crate) fn has_paths(&self) -> bool {
        self.paths.is_some()
    }

    pub(crate) fn has_word_prefix(&self) -> bool {
        self.paths.as_ref().is_some_and(|paths| paths.word_prefix)
    }

    fn split(&self, i: usize) -> Split {
        self.paths
            .as_ref()
            .map_or_else(Split::default, |paths| paths.splits[i])
    }

    /// Local indices marked [`ItemKind::PathMatched`] to exclude after matching [`Chunk::names`].
    pub(crate) fn by_path(&self) -> Option<&[u32]> {
        self.paths.as_ref().map(|paths| &paths.by_path[..])
    }

    pub(crate) fn names(&self) -> &Chunk {
        match &self.paths {
            Some(paths) => paths.names.get_or_init(|| paths.names_of(self)),
            None => self,
        }
    }

    pub(crate) fn item_lower(&self, i: usize) -> &[u8] {
        &self.lower()[self.starts[i] as usize..self.starts[i + 1] as usize - 1]
    }

    pub(crate) fn id(&self, i: usize) -> u32 {
        self.ids[i]
    }

    pub(crate) fn bucket(&self) -> u32 {
        self.bucket
    }

    pub(crate) fn text(&self) -> &[u8] {
        self.text.as_bytes()
    }

    pub(crate) fn lower(&self) -> &[u8] {
        self.lower.as_deref().unwrap_or(self.text.as_bytes())
    }

    /// The start offset of item `i`, or the text's length for `i == len`.
    pub(crate) fn start(&self, i: usize) -> usize {
        self.starts[i] as usize
    }

    /// The item containing byte `offset`, searching forward from item `from`: hits come in increasing
    /// order, so a forward walk is cheaper than a binary search.
    pub(crate) fn item_at(&self, offset: usize, from: usize) -> usize {
        let mut i = from;
        while self.starts[i + 1] as usize <= offset {
            i += 1;
        }
        i
    }
}

#[derive(Debug, Default)]
pub(crate) struct Store {
    pub(crate) revision: u64,
    chunks: Vec<Arc<Chunk>>,
    /// `ends[k]` counts the items in the first `k + 1` chunks.
    ends: Vec<usize>,
    order: Vec<usize>,
    open: Vec<(u32, ChunkBuf)>,
    /// Keyed by id so annotations stay with their items when chunks are rebuilt or sorted.
    annotations: FxHashMap<u32, Box<str>>,
}

impl Store {
    pub(crate) fn add(&mut self, first: u32, batch: ItemBatch) {
        let (bucket, pieces, annotations) = batch.into_parts();
        self.annotations.extend(
            annotations
                .into_iter()
                .map(|(at, annotation)| (first.wrapping_add(at), annotation)),
        );
        let mut next = first;
        for mut piece in pieces {
            piece.number(next);
            next = next.wrapping_add(index(piece.len()));
            self.add_piece(bucket, piece);
        }
    }

    /// Seals pending items and rebuilds chunks containing revised items, keeping ids and order.
    /// Returns the first chunk rebuilt by either operation.
    pub(crate) fn revise(&mut self, changes: Vec<(u32, ItemBatch)>) -> Option<usize> {
        self.revision += 1;
        let mut first = self.seal();
        let mut revised = FxHashMap::default();
        for (id, batch) in changes {
            let (_, mut pieces, mut annotations) = batch.into_parts();
            if pieces.len() == 1
                && let Some(piece) = pieces.pop().filter(|piece| piece.len() == 1)
            {
                revised.insert(id, (piece, annotations.pop()));
            }
        }
        let mut splits = Vec::new();
        for (k, chunk) in self.chunks.iter_mut().enumerate() {
            if revised.is_empty() {
                break;
            }
            if !chunk.ids.iter().any(|id| revised.contains_key(id)) {
                continue;
            }
            let mut fresh = ChunkBuf::default();
            for (i, &id) in chunk.ids.iter().enumerate() {
                if fresh.is_full() {
                    splits.push((k, std::mem::take(&mut fresh).seal(chunk.bucket())));
                }
                if let Some((mut piece, annotation)) = revised.remove(&id) {
                    if let Some((_, text)) = annotation {
                        self.annotations.insert(id, text);
                    } else {
                        self.annotations.remove(&id);
                    }
                    piece.number(id);
                    fresh.append(piece);
                } else {
                    fresh.push_stored(chunk, i);
                }
            }
            *chunk = Arc::new(fresh.seal(chunk.bucket()));
            first = Some(first.map_or(k, |old| old.min(k)));
        }
        if !splits.is_empty() {
            self.insert_splits(splits);
        }
        first
    }

    /// A split shifts later indices. Each full piece precedes its original chunk's remainder.
    fn insert_splits(&mut self, splits: Vec<(usize, Chunk)>) {
        let mut splits = splits.into_iter().peekable();
        self.order.clear();
        self.ends.clear();
        for (k, chunk) in std::mem::take(&mut self.chunks).into_iter().enumerate() {
            while let Some((_, piece)) = splits.next_if(|(at, _)| *at == k) {
                self.push_chunk(piece);
            }
            self.push_shared(chunk);
        }
    }

    fn add_piece(&mut self, bucket: u32, piece: ChunkBuf) {
        let slot = match self.open.iter().position(|(b, _)| *b == bucket) {
            Some(slot) => slot,
            None => {
                self.open.push((bucket, ChunkBuf::default()));
                self.open.len() - 1
            }
        };
        let open = &mut self.open[slot].1;
        if open.len() == 0 {
            *open = piece;
        } else if open.fits(&piece) {
            open.append(piece);
        } else {
            let full = std::mem::replace(open, piece);
            self.push_chunk(full.seal(bucket));
        }
        if self.open[slot].1.is_full() {
            let full = std::mem::take(&mut self.open[slot].1);
            self.push_chunk(full.seal(bucket));
        }
    }

    pub(crate) fn has_annotations(&self) -> bool {
        !self.annotations.is_empty()
    }

    pub(crate) fn annotation(&self, id: u32) -> Option<&str> {
        self.annotations.get(&id).map(|annotation| &**annotation)
    }

    pub(crate) fn has_open(&self) -> bool {
        self.open.iter().any(|(_, buf)| buf.len() > 0)
    }

    /// Seals every open chunk so its items can be matched. Returns the first rebuilt chunk, if any.
    /// The cache must discard results from that chunk onwards.
    pub(crate) fn seal(&mut self) -> Option<usize> {
        let mut rebuilt: Option<usize> = None;
        for (bucket, buf) in std::mem::take(&mut self.open) {
            if buf.len() == 0 {
                continue;
            }
            match self.small_newest(bucket, &buf) {
                Some(k) => {
                    self.extend_chunk(k, buf);
                    rebuilt = Some(rebuilt.map_or(k, |first| first.min(k)));
                }
                None => self.push_chunk(buf.seal(bucket)),
            }
        }
        rebuilt
    }

    /// Extending small chunks limits fragmentation, but invalidates all later cached results.
    fn small_newest(&self, bucket: u32, buf: &ChunkBuf) -> Option<usize> {
        let end = self.order.partition_point(|&k| self.chunks[k].bucket() <= bucket);
        let k = *self.order[..end].last()?;
        let chunk = &self.chunks[k];
        let fits = chunk.len() + buf.len() <= CHUNK_ITEMS && chunk.text.len() + buf.text.len() <= CHUNK_BYTES;
        (chunk.bucket() == bucket
            && chunk.len() < SMALL_CHUNK
            && fits
            && self.uncovered(k + 1) <= CHUNK_ITEMS)
            .then_some(k)
    }

    fn extend_chunk(&mut self, k: usize, buf: ChunkBuf) {
        let added = buf.len();
        let mut items = ChunkBuf::reopen(&self.chunks[k]);
        items.append(buf);
        let bucket = self.chunks[k].bucket();
        self.chunks[k] = Arc::new(items.seal(bucket));
        for end in &mut self.ends[k..] {
            *end += added;
        }
    }

    fn push_shared(&mut self, chunk: Arc<Chunk>) {
        let bucket = chunk.bucket();
        let at = self.order.partition_point(|&k| self.chunks[k].bucket() <= bucket);
        self.order.insert(at, self.chunks.len());
        self.ends
            .push(self.ends.last().copied().unwrap_or(0) + chunk.len());
        self.chunks.push(chunk);
    }

    fn push_chunk(&mut self, chunk: Chunk) {
        self.push_shared(Arc::new(chunk));
    }

    #[cfg(test)]
    pub(crate) fn of_chunks(lists: &[&[&str]]) -> Self {
        let mut store = Self::default();
        let mut next = 0u32;
        for items in lists {
            let mut buf = ChunkBuf::default();
            for item in *items {
                buf.push_id(item, Split::default(), next);
                next += 1;
            }
            store.push_chunk(buf.seal(0));
        }
        store
    }

    /// The sealed chunks in storage order: arrival order, until a sort puts the sorted chunks first.
    /// Cached results and [`Store::order`] index into this slice.
    pub(crate) fn chunks(&self) -> &[Arc<Chunk>] {
        &self.chunks
    }

    pub(crate) fn uncovered(&self, n: usize) -> usize {
        let total = self.ends.last().copied().unwrap_or(0);
        total - n.checked_sub(1).map_or(0, |last| self.ends[last])
    }

    /// The display order: indices into [`Store::chunks`].
    pub(crate) fn order(&self) -> &[usize] {
        &self.order
    }

    /// Reject a stale sort if the original chunks changed. Later arrivals follow their sorted bucket.
    pub(crate) fn replace_sorted(&mut self, base: &[Arc<Chunk>], sorted: Vec<Chunk>) -> bool {
        let unchanged = self.chunks.get(..base.len()).is_some_and(|first| {
            first
                .iter()
                .zip(base)
                .all(|(chunk, sorted_from)| Arc::ptr_eq(chunk, sorted_from))
        });
        if !unchanged {
            return false;
        }
        let later: Vec<Arc<Chunk>> = self.chunks.drain(base.len()..).collect();
        self.chunks.clear();
        self.ends.clear();
        self.order.clear();
        for chunk in sorted {
            self.push_chunk(chunk);
        }
        for chunk in later {
            self.push_shared(chunk);
        }
        true
    }
}

/// Break ties by id to make the order deterministic.
pub(crate) fn sorted(chunks: &[Arc<Chunk>]) -> Vec<Chunk> {
    let mut buckets: Vec<u32> = chunks.iter().map(|c| c.bucket()).collect();
    buckets.sort_unstable();
    buckets.dedup();
    let mut out = Vec::new();
    for bucket in buckets {
        if chunks.iter().all(|c| c.bucket() != bucket || c.paths.is_none()) {
            // Avoid carrying a split per item when the whole bucket is plain text.
            let mut items: Vec<(&str, u32, bool)> = chunks
                .iter()
                .filter(|c| c.bucket() == bucket)
                .flat_map(|c| (0..c.len()).map(move |i| (c.item(i), c.id(i), c.altered(i))))
                .collect();
            items.sort_unstable();
            let mut buf = ChunkBuf::default();
            for (text, id, altered) in items {
                if buf.is_full() {
                    out.push(std::mem::take(&mut buf).seal(bucket));
                }
                buf.push_text_id(text, id);
                buf.keep_altered(altered);
            }
            if buf.len() > 0 {
                out.push(buf.seal(bucket));
            }
            continue;
        }
        let mut items: Vec<(&Chunk, usize)> = chunks
            .iter()
            .filter(|c| c.bucket() == bucket)
            .flat_map(|c| (0..c.len()).map(move |i| (&**c, i)))
            .collect();
        items.sort_unstable_by(|(a, i), (b, j)| (a.item(*i), a.id(*i)).cmp(&(b.item(*j), b.id(*j))));
        let mut buf = ChunkBuf::default();
        for (chunk, i) in items {
            if buf.is_full() {
                out.push(std::mem::take(&mut buf).seal(bucket));
            }
            buf.push_stored(chunk, i);
        }
        if buf.len() > 0 {
            out.push(buf.seal(bucket));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items(chunk: &Chunk) -> Vec<(&str, u32)> {
        (0..chunk.len()).map(|i| (chunk.item(i), chunk.id(i))).collect()
    }

    fn batch<const N: usize>(bucket: u32, texts: [&str; N]) -> ItemBatch {
        let mut batch = ItemBatch::in_bucket(bucket);
        batch.extend(texts);
        batch
    }

    fn shown(store: &Store) -> Vec<Vec<(&str, u32)>> {
        store.order().iter().map(|&k| items(&store.chunks()[k])).collect()
    }

    #[test]
    fn chunks_split_at_the_item_and_byte_limits() {
        let many: Vec<String> = (0..CHUNK_ITEMS + 10).map(|i| format!("i{i}")).collect();
        let chunks = Chunk::build(many.iter().map(String::as_str));
        assert_eq!(
            chunks.iter().map(Chunk::len).collect::<Vec<_>>(),
            [CHUNK_ITEMS, 10]
        );
        let long = "x".repeat(CHUNK_BYTES / 2 + 1);
        let chunks = Chunk::build([long.as_str(), &long, &long]);
        assert_eq!(chunks.iter().map(Chunk::len).collect::<Vec<_>>(), [2, 1]);
        let huge = "é".repeat(MAX_ITEM_BYTES);
        let chunks = Chunk::build([huge.as_str()]);
        assert_eq!(chunks[0].item(0).len(), MAX_ITEM_BYTES);
    }

    #[test]
    fn a_clipped_directory_can_leave_the_name_at_the_end_of_the_item() {
        let dir = "é".repeat(MAX_ITEM_BYTES / 2);
        let mut paths = ItemBatch::new();
        paths.push_as(&format!("{dir}/x"), ItemKind::Path);
        paths.push_as("x", ItemKind::InDir(&dir));
        let mut store = Store::default();
        store.add(0, paths);
        store.seal();
        for chunk in store.chunks() {
            assert_eq!(chunk.names().item(0), "");
        }
        assert_eq!(store.chunks()[1].own(0), "");
    }

    #[test]
    fn revisions_split_large_chunks_without_reordering_the_bucket() {
        let mut store = Store::default();
        store.add(0, batch(2, ["first", "second", "third"]));
        store.add(3, batch(1, ["top"]));
        store.seal();
        let large = "x".repeat(CHUNK_BYTES);
        let mut replacement = ItemBatch::new();
        replacement.push_annotated("second", ItemKind::InDir(&large), "new");
        assert_eq!(store.revise(vec![(1, replacement)]), Some(0));
        assert_eq!(store.chunks().len(), 3);
        assert_eq!(store.uncovered(1), 2);
        assert_eq!(store.uncovered(2), 1);
        assert_eq!(store.chunks()[0].own(1), "second");
        assert_eq!(store.annotation(1), Some("new"));
        assert_eq!(
            shown(&store).concat().iter().map(|row| row.1).collect::<Vec<_>>(),
            [3, 0, 1, 2]
        );
        assert_eq!(store.revise(vec![(2, batch(0, ["last"]))]), Some(1));
        assert_eq!(store.chunks()[1].item(0), "last");
    }

    #[test]
    fn revising_an_unknown_id_cannot_annotate_a_future_row() {
        let mut store = Store::default();
        let mut unknown = ItemBatch::new();
        unknown.push_annotated("not here", ItemKind::Text, "bad");
        assert_eq!(store.revise(vec![(0, unknown)]), None);
        assert!(!store.has_annotations());
        store.add(0, batch(0, ["real"]));
        assert_eq!(store.annotation(0), None);
    }

    #[test]
    fn sorting_buckets_keeps_ids_with_their_items() {
        let mut store = Store::default();
        store.add(0, batch(1, ["b", "a"]));
        store.add(2, batch(0, ["z", "y"]));
        store.seal();
        let base = store.chunks().to_vec();
        let late: Vec<String> = (0..CHUNK_ITEMS).map(|i| format!("late {i}")).collect();
        let mut full = ItemBatch::in_bucket(1);
        full.extend(&late);
        store.add(4, full);
        assert!(store.replace_sorted(&base, sorted(&base)));
        let shown = shown(&store);
        assert_eq!(shown[..2], [vec![("y", 3), ("z", 2)], vec![("a", 1), ("b", 0)]]);
        assert_eq!((shown.len(), shown[2][0]), (3, ("late 0", 4)));
        assert_eq!(store.uncovered(0), 4 + CHUNK_ITEMS);
        store.add(9_000, batch(0, ["more"]));
        store.seal();
        let base = store.chunks().to_vec();
        let stale = sorted(&base);
        store.add(9_001, batch(0, ["again"]));
        assert_eq!(
            store.seal(),
            Some(3),
            "the small newest chunk of bucket 0 takes the item"
        );
        assert!(
            !store.replace_sorted(&base, stale),
            "a rebuilt chunk voids the sort"
        );
    }

    #[test]
    fn paths_keep_how_they_split_through_merging_and_sorting() {
        let mut store = Store::default();
        let mut paths = ItemBatch::new();
        paths.push("plain");
        paths.push_as("b/zed", ItemKind::Path);
        paths.push_as("main.rs", ItemKind::InDir("~/src/"));
        paths.push_as("c/d/", ItemKind::PathMatched);
        store.add(0, batch(0, ["a/x"]));
        store.add(1, paths);
        store.seal();
        let base = store.chunks().to_vec();
        assert!(store.replace_sorted(&base, sorted(&base)));
        let chunk = &store.chunks()[0];
        let own: Vec<&str> = (0..chunk.len()).map(|i| chunk.own(i)).collect();
        assert_eq!(own, ["a/x", "b/zed", "c/d/", "plain", "main.rs"]);
        assert_eq!(chunk.item(4), "~/src/main.rs");
        let names = chunk.names();
        let names: Vec<&str> = (0..names.len()).map(|i| names.item(i)).collect();
        assert_eq!(names, ["a/x", "zed", "d/", "plain", "main.rs"]);
        assert_eq!(chunk.by_path(), Some(&[2][..]));
        assert_eq!((name_start("a/b/"), name_start("/"), name_start("x")), (2, 0, 0));
    }

    #[test]
    fn texts_sort_alone_and_with_paths_alike() {
        let texts = ["b", "a\nfeed", "a", "B", "a"];
        let plain = [batch(0, texts), batch(0, ["c", "a"])];
        let mut with_path = batch(0, ["c", "a"]);
        // One path switches the whole bucket to the sort that preserves splits.
        with_path.push_as("a/b", ItemKind::Path);
        let mixed = [batch(0, texts), with_path];
        let mut orders = Vec::new();
        for batches in [plain, mixed] {
            let mut store = Store::default();
            let mut first = 0;
            for b in batches {
                let n = u32::try_from(b.len()).expect("small");
                store.add(first, b);
                store.seal();
                first += n;
            }
            let base = store.chunks().to_vec();
            assert!(store.replace_sorted(&base, sorted(&base)));
            let order: Vec<(String, u32)> = shown(&store)
                .concat()
                .into_iter()
                .filter(|&(t, _)| t != "a/b")
                .map(|(t, id)| (t.to_owned(), id))
                .collect();
            orders.push(order);
            assert_eq!(store.chunks()[0].has_paths(), orders.len() == 2);
        }
        assert_eq!(orders[0], orders[1]);
        let expected = [
            ("B", 3),
            ("a", 2),
            ("a", 4),
            ("a", 6),
            ("a feed", 1),
            ("b", 0),
            ("c", 5),
        ];
        assert_eq!(orders[0], expected.map(|(t, id)| (t.to_owned(), id)));
    }
}
