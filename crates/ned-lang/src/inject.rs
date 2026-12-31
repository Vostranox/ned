// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Parse embedded languages as layers over disjoint ranges of the host text.
//! Combine adjacent sites of `injection.combined` into one document. A blank line
//! separates runs so each item's doc comments parse independently.
//! Untouched layers keep their subtrees and shift them lazily on first access.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::iter::Peekable;
use std::ops::{ControlFlow, Range};
use std::sync::{Arc, OnceLock};

use ned_base::{CancelToken, ColumnUnit, LanguageId, Version};
use ned_text::{Text, TxMap};
use tree_sitter::{Node, Parser, Point, QueryCursor, Tree};

use crate::grammar::{Grammar, Grammars};
use crate::highlight::{self, LayerSpan};
use crate::parse::{self, Moves, ParseError, SyntaxTree, edited, merge, point_at};
use crate::query::{LangQuery, Match, Queries, QueryKind, QuerySet};
use crate::registry::Languages;

/// Allow a macro inside a fenced code block inside a doc comment.
pub const MAX_DEPTH: u8 = 3;

/// Stop adding layers at this limit so even a pathological file can finish parsing.
pub const MAX_LAYERS: usize = 10_000;

/// A module-wide macro would defeat the overlap index. Check wide layers separately.
const WIDE_LAYER_BYTES: usize = 16 * 1024;

const POLL_EVERY: usize = 256;

/// Reparse small layers from scratch. Some external scanners, including Markdown's inline
/// scanner, give different results on incremental parses.
const REUSE_LAYER_BYTES: usize = 4 * 1024;

pub trait InjectionResolver: Send + Sync {
    fn resolve(&self, name: &str) -> Resolution;
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Resolution {
    Ready(Target),
    /// Keep the site for a later parse while the caller prepares the grammar or queries.
    Pending,
    /// Loading failed. Another pattern can supply this site until the grammar is reloaded.
    Unavailable,
    Unknown,
}

#[derive(Clone, Debug)]
pub struct Target {
    pub language: LanguageId,
    pub grammar: Grammar,
    pub queries: Arc<QuerySet>,
}

/// The caller prepares pending languages between parses.
#[derive(Clone, Debug)]
pub struct LoadedLanguages {
    pub languages: Arc<Languages>,
    pub grammars: Grammars,
    pub queries: Arc<Queries>,
}

impl InjectionResolver for LoadedLanguages {
    fn resolve(&self, name: &str) -> Resolution {
        let Some(def) = self
            .languages
            .for_injection(name)
            .and_then(|id| self.languages.get(id))
        else {
            return Resolution::Unknown;
        };
        let Some(spec) = &def.grammar else {
            return Resolution::Pending;
        };
        let Some(grammar) = self.grammars.get(spec) else {
            // A static lookup already tried to load the grammar.
            return if spec.link == crate::Link::Static || self.grammars.failed(spec) {
                Resolution::Unavailable
            } else {
                Resolution::Pending
            };
        };
        match self.queries.get(def.id) {
            Some(queries) if queries.is_current(&def, &grammar) => Resolution::Ready(Target {
                language: def.id,
                grammar,
                queries,
            }),
            _ => Resolution::Pending,
        }
    }
}

#[derive(Clone, Debug)]
pub struct InjectionLayer {
    parsed: Arc<Tree>,
    parsed_at: (usize, Point),
    tree: OnceLock<SyntaxTree>,
    text: Text,
    version: Version,
    grammar: u64,
    queries: Arc<QuerySet>,
    /// Add `shift` to the original sites and ranges to locate them in `text`.
    sites: Arc<[Site]>,
    ranges: Arc<[Range<usize>]>,
    shift: isize,
    key: Key,
    combined: bool,
    /// The layer it was found in; `None` for the host.
    parent: Option<Key>,
    highlights: Option<Arc<[LayerSpan]>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Key {
    depth: u8,
    language: LanguageId,
    pattern: usize,
    span: Range<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Site {
    /// Covers all captures, including a language name that can change outside the injected text.
    extent: Range<usize>,
    content: Vec<Range<usize>>,
}

/// Carry pending sites across edits so later parses keep reporting them until loading finishes.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingSite {
    name: Arc<str>,
    extent: Range<usize>,
    depth: u8,
    parent: Option<Key>,
}

impl InjectionLayer {
    /// The first access shifts the parsed tree into the host's current text and version.
    pub fn tree(&self) -> &SyntaxTree {
        self.tree.get_or_init(|| {
            SyntaxTree::moved(
                &self.parsed,
                self.key.language,
                self.grammar,
                self.parsed_at,
                (self.key.span.start, point_at(&self.text, self.key.span.start)),
                &self.text,
                self.version,
            )
        })
    }

    pub fn queries(&self) -> &Arc<QuerySet> {
        &self.queries
    }

    /// The byte ranges parsed by this layer, sorted and disjoint, in the host tree's text.
    pub fn ranges(&self) -> impl ExactSizeIterator<Item = Range<usize>> + '_ {
        self.ranges.iter().map(|r| shift(r, self.shift))
    }

    /// Original ranges and the shift to apply when clipping highlights.
    pub(crate) fn parsed_ranges(&self) -> (&[Range<usize>], isize) {
        (&self.ranges, self.shift)
    }

    pub fn span(&self) -> Range<usize> {
        self.key.span.clone()
    }

    pub fn depth(&self) -> u8 {
        self.key.depth
    }

    pub(crate) fn tree_language(&self) -> LanguageId {
        self.key.language
    }

    /// Whether the layer comes from an `injection.combined` pattern, even for a run of one site.
    pub fn is_combined(&self) -> bool {
        self.combined
    }

    pub(crate) fn highlights(&self) -> Option<&[LayerSpan]> {
        self.highlights.as_deref()
    }

    fn target(&self) -> Target {
        Target {
            language: self.key.language,
            grammar: self.queries.grammar().clone(),
            queries: self.queries.clone(),
        }
    }

    fn extents(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        self.sites.iter().map(|s| shift(&s.extent, self.shift))
    }

    fn sites_now(&self) -> impl Iterator<Item = Site> + '_ {
        self.sites.iter().map(|s| Site {
            extent: shift(&s.extent, self.shift),
            content: s.content.iter().map(|r| shift(r, self.shift)).collect(),
        })
    }

    fn moved(&self, delta: isize, parent: Option<Key>, text: &Text, version: Version) -> Self {
        Self {
            parsed: self.parsed.clone(),
            parsed_at: self.parsed_at,
            tree: OnceLock::new(),
            text: text.clone(),
            version,
            grammar: self.grammar,
            queries: self.queries.clone(),
            sites: self.sites.clone(),
            ranges: self.ranges.clone(),
            shift: self.shift + delta,
            key: Key {
                span: shift(&self.key.span, delta),
                ..self.key.clone()
            },
            combined: self.combined,
            parent,
            highlights: self.highlights.clone(),
        }
    }
}

/// Dropping the last clone can free many trees. See [`Parsed`](crate::Parsed).
#[derive(Clone, Debug, Default)]
pub struct Injections {
    layers: Arc<[InjectionLayer]>,
    /// Largest end through index `i`, excluding wide layers.
    max_end: Arc<[usize]>,
    wide: Arc<[usize]>,
    pending: Arc<[PendingSite]>,
    searched: Option<Arc<QuerySet>>,
    /// Unique in the process for each search (`parse::next_serial`), 0 without a search.
    serial: u64,
}

impl Injections {
    fn new(mut layers: Vec<InjectionLayer>, pending: Vec<PendingSite>, searched: Arc<QuerySet>) -> Self {
        let order = |k: &Key| (k.span.start, k.depth, k.span.end, k.language, k.pattern);
        layers.sort_by_key(|l| order(&l.key));
        let is_wide = |l: &InjectionLayer| l.key.span.len() > WIDE_LAYER_BYTES;
        let max_end = layers
            .iter()
            .scan(0, |end, l| {
                if !is_wide(l) {
                    *end = l.key.span.end.max(*end);
                }
                Some(*end)
            })
            .collect();
        let wide = (0..layers.len()).filter(|&i| is_wide(&layers[i])).collect();
        Self {
            layers: layers.into(),
            max_end,
            wide,
            pending: pending.into(),
            searched: Some(searched),
            serial: crate::parse::next_serial(),
        }
    }

    /// Only valid for appended text. All existing ranges must stay in place.
    pub(crate) fn extended(&self, text: &Text, version: Version) -> Self {
        let layers: Vec<InjectionLayer> = self
            .layers
            .iter()
            .map(|layer| layer.moved(0, layer.parent.clone(), text, version))
            .collect();
        Self {
            layers: layers.into(),
            ..self.clone()
        }
    }

    pub(crate) fn serial(&self) -> u64 {
        self.serial
    }

    /// Every layer, sorted by span start.
    pub fn layers(&self) -> &[InjectionLayer] {
        &self.layers
    }

    pub fn len(&self) -> usize {
        self.layers.len()
    }

    /// Whether there are no parsed layers, even if some sites are pending.
    pub fn is_empty(&self) -> bool {
        self.layers.is_empty()
    }

    /// Preserve layer order across both indexes because it breaks ties when highlighting.
    pub fn overlapping(&self, range: Range<usize>) -> impl Iterator<Item = &InjectionLayer> {
        let meets = move |l: &InjectionLayer| l.key.span.start < range.end && l.key.span.end > range.start;
        let first = self.max_end.partition_point(|end| *end <= range.start);
        let near = (first..self.layers.len())
            .take_while(move |&i| self.layers[i].key.span.start < range.end)
            .filter(move |&i| self.layers[i].key.span.len() <= WIDE_LAYER_BYTES && meets(&self.layers[i]));
        let wide = self.wide.iter().copied().filter(move |&i| meets(&self.layers[i]));
        Ascending(near.peekable(), wide.peekable()).map(|i| &self.layers[i])
    }
}

struct Ascending<A: Iterator, B: Iterator>(Peekable<A>, Peekable<B>);

impl<A: Iterator<Item = usize>, B: Iterator<Item = usize>> Iterator for Ascending<A, B> {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        match (self.0.peek(), self.1.peek()) {
            (Some(a), Some(b)) if b < a => self.1.next(),
            (Some(_), _) => self.0.next(),
            (None, _) => self.1.next(),
        }
    }
}

pub(crate) struct Update<'a> {
    pub(crate) host: &'a SyntaxTree,
    pub(crate) host_queries: &'a Arc<QuerySet>,
    pub(crate) resolver: &'a dyn InjectionResolver,
    pub(crate) previous: Option<Previous<'a>>,
    pub(crate) cancel: &'a CancelToken,
    pub(crate) deadline: Option<crate::parse::Deadline>,
    /// Restrict chunk searches to the trusted range because the host paints only there.
    pub(crate) within: Option<Range<usize>>,
}

pub(crate) struct Previous<'a> {
    pub(crate) injections: &'a Injections,
    /// Every transaction since, oldest first.
    pub(crate) edits: &'a [Arc<TxMap>],
    /// The same transactions composed, for positions ([`Side::End`](crate::parse::Side)).
    pub(crate) moves: &'a Moves,
    /// Merge edited text with tree-sitter's changed ranges, which can miss text-only changes.
    pub(crate) changed: &'a [Range<usize>],
}

pub(crate) fn update(u: Update<'_>, parser: &mut Parser) -> Result<(Injections, Vec<Arc<str>>), ParseError> {
    let mut b = Builder {
        text: u.host.text(),
        version: u.host.version(),
        resolver: u.resolver,
        cancel: u.cancel,
        deadline: u.deadline,
        parser,
        cursor: QueryCursor::new(),
        scratch: String::new(),
        layers: Vec::new(),
        remaining: MAX_LAYERS,
        pending: Vec::new(),
    };
    let host = Level {
        tree: u.host,
        queries: u.host_queries,
        parent_queries: None,
        clip: None,
        depth: 1,
        key: None,
    };
    // A pending winner that fails can uncover a lower-priority pattern at the same site.
    let incremental = u.previous.as_ref().filter(|p| {
        p.injections
            .searched
            .as_ref()
            .is_some_and(|searched| Arc::ptr_eq(searched, u.host_queries))
    });
    match incremental {
        Some(previous) => {
            let mut changed = previous.changed.to_vec();
            changed.extend(
                previous
                    .injections
                    .pending
                    .iter()
                    .filter(|p| !matches!(u.resolver.resolve(&p.name), Resolution::Pending))
                    .map(|p| previous.moves.apply_range(&p.extent)),
            );
            let changed = merge(changed);
            let old = Old::new(previous, &changed);
            let widened = widened(changed.clone());
            b.update_level(&host, None, &widened, &old)?;
        }
        None => {
            let within = u.within.map(|r| [r]);
            b.add(&host, within.as_ref().map(|r| r.as_slice()))?;
        }
    }
    let Builder {
        layers, mut pending, ..
    } = b;
    pending.sort_by(|a, b| {
        (&a.name, a.extent.start, a.extent.end, a.depth).cmp(&(
            &b.name,
            b.extent.start,
            b.extent.end,
            b.depth,
        ))
    });
    pending.dedup();
    // Even a load that finished during this search needs another pass over its sites.
    let mut names: Vec<Arc<str>> = pending.iter().map(|p| p.name.clone()).collect();
    names.dedup();
    Ok((Injections::new(layers, pending, u.host_queries.clone()), names))
}

struct Found {
    target: Target,
    pattern: usize,
    combined: bool,
    site: Site,
}

struct Level<'t> {
    tree: &'t SyntaxTree,
    queries: &'t Arc<QuerySet>,
    parent_queries: Option<&'t Arc<QuerySet>>,
    /// Clip nested injections to the layer's ranges because nodes can span gaps.
    /// `None` for the host.
    clip: Option<&'t [Range<usize>]>,
    depth: u8,
    key: Option<Key>,
}

struct Old<'a> {
    layers: HashMap<Option<&'a Key>, Vec<&'a InjectionLayer>>,
    pending: HashMap<Option<&'a Key>, Vec<&'a PendingSite>>,
    edits: &'a [Arc<TxMap>],
    moves: &'a Moves,
    changed: &'a [Range<usize>],
}

impl<'a> Old<'a> {
    fn new(previous: &Previous<'a>, changed: &'a [Range<usize>]) -> Self {
        let mut layers: HashMap<Option<&'a Key>, Vec<&'a InjectionLayer>> = HashMap::new();
        for layer in previous.injections.layers.iter() {
            layers.entry(layer.parent.as_ref()).or_default().push(layer);
        }
        let mut pending: HashMap<Option<&'a Key>, Vec<&'a PendingSite>> = HashMap::new();
        for site in previous.injections.pending.iter() {
            pending.entry(site.parent.as_ref()).or_default().push(site);
        }
        Self {
            layers,
            pending,
            edits: previous.edits,
            moves: previous.moves,
            changed,
        }
    }

    fn children(&self, parent: Option<&'a Key>) -> &[&'a InjectionLayer] {
        self.layers.get(&parent).map_or(&[], Vec::as_slice)
    }

    fn pending(&self, parent: Option<&'a Key>) -> &[&'a PendingSite] {
        self.pending.get(&parent).map_or(&[], Vec::as_slice)
    }

    fn moved(&self, r: &Range<usize>) -> Range<usize> {
        self.moves.apply_range(r)
    }

    fn moved_site(&self, site: Site) -> Site {
        Site {
            extent: self.moved(&site.extent),
            content: site.content.iter().map(|r| self.moved(r)).collect(),
        }
    }

    /// An edit in a gap can split a combined run even when every site is unchanged.
    fn untouched(&self, layer: &InjectionLayer, changed: &[Range<usize>]) -> bool {
        !touches(changed, &self.moved(&layer.key.span))
            && layer.extents().all(|e| !touches(changed, &self.moved(&e)))
    }
}

#[derive(Default)]
struct Group<'a> {
    old: Vec<&'a InjectionLayer>,
    /// New sites and surviving sites from runs that lost a match.
    fresh: Vec<Site>,
    target: Option<Target>,
}

/// An untouched run stays whole. Split changed runs into individual sites.
struct Stretch {
    first: Range<usize>,
    last: Range<usize>,
    /// Index in `Group::old` of the run this stretch came from, if any.
    origin: Option<usize>,
    /// The site; `None` for a whole old run.
    site: Option<Site>,
}

impl Stretch {
    fn of(site: Site, origin: Option<usize>) -> Self {
        Self {
            first: site.extent.clone(),
            last: site.extent.clone(),
            origin,
            site: Some(site),
        }
    }
}

#[derive(Default)]
struct Reuse<'a> {
    by: HashMap<(usize, LanguageId), Vec<Candidate<'a>>>,
}

struct Candidate<'a> {
    now: Range<usize>,
    layer: &'a InjectionLayer,
    taken: bool,
}

impl<'a> Reuse<'a> {
    fn add(&mut self, layer: &'a InjectionLayer, now: Range<usize>) {
        self.by
            .entry((layer.key.pattern, layer.key.language))
            .or_default()
            .push(Candidate {
                now,
                layer,
                taken: false,
            });
    }

    /// The first unused layer of `pattern` and `language` whose new span overlaps or touches `span`.
    fn take(
        &mut self,
        pattern: usize,
        language: LanguageId,
        span: &Range<usize>,
    ) -> Option<&'a InjectionLayer> {
        let candidate = self
            .by
            .get_mut(&(pattern, language))?
            .iter_mut()
            .find(|c| !c.taken && c.now.start <= span.end && span.start <= c.now.end)?;
        candidate.taken = true;
        Some(candidate.layer)
    }
}

struct Builder<'a, 'p> {
    text: &'a Text,
    version: Version,
    resolver: &'a dyn InjectionResolver,
    cancel: &'a CancelToken,
    deadline: Option<crate::parse::Deadline>,
    parser: &'p mut Parser,
    cursor: QueryCursor,
    scratch: String,
    layers: Vec<InjectionLayer>,
    remaining: usize,
    pending: Vec<PendingSite>,
}

impl Builder<'_, '_> {
    fn update_level<'a>(
        &mut self,
        level: &Level<'_>,
        old_parent: Option<&'a Key>,
        changed: &[Range<usize>],
        old: &Old<'a>,
    ) -> Result<(), ParseError> {
        for site in old.pending(old_parent) {
            let extent = old.moved(&site.extent);
            if !touches(changed, &extent) {
                self.pending.push(PendingSite {
                    extent,
                    parent: level.key.clone(),
                    ..(*site).clone()
                });
            }
        }
        let mut fresh = self.sites(level, Some(changed))?;
        // Only matches with content outside the edit can compete with an untouched site.
        fresh.at.retain(|content, _| !touches(changed, &span_of(content)));
        let mut groups: BTreeMap<(usize, LanguageId), Group<'a>> = BTreeMap::new();
        let mut reuse = Reuse::default();
        for &layer in old.children(old_parent) {
            if layer.combined {
                let group = groups.entry((layer.key.pattern, layer.key.language)).or_default();
                if fresh.at.is_empty() {
                    group.old.push(layer);
                    continue;
                }
                let surviving = || {
                    layer
                        .sites_now()
                        .map(move |s| old.moved_site(s))
                        .filter(move |s| !touches(changed, &s.extent))
                };
                let displaced: HashSet<_> = surviving()
                    .filter(|s| fresh.displaces(&layer.key, &s.content))
                    .map(|s| s.content)
                    .collect();
                if displaced.is_empty() {
                    group.old.push(layer);
                } else {
                    // The gaps and children of this run must be found again.
                    group.target = Some(layer.target());
                    group
                        .fresh
                        .extend(surviving().filter(|s| !displaced.contains(&s.content)));
                }
            } else if old.untouched(layer, changed) {
                if !fresh.at.is_empty() {
                    let ranges: Vec<_> = layer.ranges().map(|r| old.moved(&r)).collect();
                    if fresh.displaces(&layer.key, &ranges) {
                        continue;
                    }
                }
                self.keep(layer, level.key.clone(), old)?;
            } else {
                reuse.add(layer, old.moved(&layer.key.span));
            }
        }
        for found in self.resolve_sites(level, fresh) {
            if found.combined {
                let group = groups.entry((found.pattern, found.target.language)).or_default();
                group.fresh.push(found.site);
                group.target = Some(found.target);
            } else {
                let span = span_of(&found.site.content);
                let previous = reuse.take(found.pattern, found.target.language, &span);
                self.add_layer(
                    level,
                    found.target,
                    found.pattern,
                    vec![found.site],
                    false,
                    previous.map(|p| (p, old)),
                )?;
            }
        }
        for ((pattern, _), group) in groups {
            self.update_group(level, pattern, group, changed, old)?;
        }
        Ok(())
    }

    fn keep<'a>(
        &mut self,
        layer: &'a InjectionLayer,
        parent: Option<Key>,
        old: &Old<'a>,
    ) -> Result<(), ParseError> {
        self.poll()?;
        if self.remaining == 0 {
            return Ok(());
        }
        self.remaining -= 1;
        let start = old.moves.apply(layer.key.span.start);
        let delta = start as isize - layer.key.span.start as isize;
        let moved = layer.moved(delta, parent, self.text, self.version);
        let key = moved.key.clone();
        for site in old.pending(Some(&layer.key)) {
            self.pending.push(PendingSite {
                extent: shift(&site.extent, delta),
                parent: Some(key.clone()),
                ..(*site).clone()
            });
        }
        self.layers.push(moved);
        for child in old.children(Some(&layer.key)) {
            self.keep(child, Some(key.clone()), old)?;
        }
        Ok(())
    }

    fn update_group<'a>(
        &mut self,
        level: &Level<'_>,
        pattern: usize,
        group: Group<'a>,
        changed: &[Range<usize>],
        old: &Old<'a>,
    ) -> Result<(), ParseError> {
        let Some(target) = group.target.or_else(|| group.old.first().map(|l| l.target())) else {
            return Ok(());
        };
        let mut stretches: Vec<Stretch> = Vec::new();
        for (r, run) in group.old.iter().enumerate() {
            if old.untouched(run, changed) {
                let mut extents = run.extents().map(|e| old.moved(&e));
                let first = extents.next().unwrap_or_default();
                let last = extents.last().unwrap_or_else(|| first.clone());
                stretches.push(Stretch {
                    first,
                    last,
                    origin: Some(r),
                    site: None,
                });
                continue;
            }
            for site in run.sites_now() {
                let site = old.moved_site(site);
                if !touches(changed, &site.extent) {
                    stretches.push(Stretch::of(site, Some(r)));
                }
            }
        }
        stretches.extend(group.fresh.into_iter().map(|site| Stretch::of(site, None)));
        stretches.sort_by_key(|s| (s.first.start, s.first.end));
        let mut used = vec![false; group.old.len()];
        let mut start = 0;
        for i in 1..=stretches.len() {
            if i < stretches.len() {
                let (a, b) = (&stretches[i - 1], &stretches[i]);
                let gap = a.last.end.saturating_sub(1)..b.first.start.max(a.last.end);
                let joined = match (a.origin, b.origin) {
                    // An unchanged gap preserves the old grouping.
                    (Some(x), Some(y)) if !touches(changed, &gap) => x == y,
                    _ => self.adjacent(&a.last, &b.first),
                };
                if joined {
                    continue;
                }
            }
            let run = &stretches[start..i];
            start = i;
            if let [
                Stretch {
                    origin: Some(r),
                    site: None,
                    ..
                },
            ] = run
            {
                used[*r] = true;
                self.keep(group.old[*r], level.key.clone(), old)?;
                continue;
            }
            let sites: Vec<Site> = run
                .iter()
                .flat_map(|s| match (&s.site, s.origin) {
                    (Some(site), _) => vec![site.clone()],
                    (None, Some(r)) => group.old[r].sites_now().map(|s| old.moved_site(s)).collect(),
                    (None, None) => Vec::new(),
                })
                .collect();
            let span = span_of(&merge(
                sites.iter().flat_map(|s| s.content.iter().cloned()).collect(),
            ));
            let origin = run.iter().find_map(|s| s.origin).filter(|&r| !used[r]);
            let previous = origin.or_else(|| {
                (0..group.old.len()).find(|&r| {
                    let now = old.moved(&group.old[r].key.span);
                    !used[r] && now.start <= span.end && span.start <= now.end
                })
            });
            if let Some(r) = previous {
                used[r] = true;
            }
            self.add_layer(
                level,
                target.clone(),
                pattern,
                sites,
                true,
                previous.map(|r| (group.old[r], old)),
            )?;
        }
        Ok(())
    }

    fn add(&mut self, level: &Level<'_>, regions: Option<&[Range<usize>]>) -> Result<(), ParseError> {
        let sites = self.sites(level, regions)?;
        let mut groups: BTreeMap<(usize, LanguageId), (Target, Vec<Site>)> = BTreeMap::new();
        for f in self.resolve_sites(level, sites) {
            if f.combined {
                groups
                    .entry((f.pattern, f.target.language))
                    .or_insert_with(|| (f.target.clone(), Vec::new()))
                    .1
                    .push(f.site);
            } else {
                self.add_layer(level, f.target, f.pattern, vec![f.site], false, None)?;
            }
        }
        for ((pattern, _), (target, mut sites)) in groups {
            sites.sort_by_key(|s| (s.extent.start, s.extent.end));
            let mut start = 0;
            for i in 1..=sites.len() {
                if i < sites.len() && self.adjacent(&sites[i - 1].extent, &sites[i].extent) {
                    continue;
                }
                let run = sites[start..i].to_vec();
                start = i;
                self.add_layer(level, target.clone(), pattern, run, true, None)?;
            }
        }
        Ok(())
    }

    fn add_layer<'a>(
        &mut self,
        level: &Level<'_>,
        target: Target,
        pattern: usize,
        sites: Vec<Site>,
        combined: bool,
        previous: Option<(&'a InjectionLayer, &Old<'a>)>,
    ) -> Result<(), ParseError> {
        self.poll()?;
        let depth = level.depth;
        if self.remaining == 0 || depth > MAX_DEPTH {
            return Ok(());
        }
        let ranges = merge(sites.iter().flat_map(|s| s.content.iter().cloned()).collect());
        // No range at all would parse the whole text.
        let Some(first) = ranges.first() else {
            return Ok(());
        };
        let start = point_at(self.text, first.start);
        let included = ts_ranges(self.text, &ranges);
        if self.parser.set_language(target.grammar.language()).is_err()
            || self.parser.set_included_ranges(&included).is_err()
        {
            return Ok(());
        }
        let span = span_of(&ranges);
        let previous = previous
            .filter(|(p, _)| {
                p.grammar == target.grammar.serial() && p.key.span.len().max(span.len()) >= REUSE_LAYER_BYTES
            })
            .map(|(p, old)| (p, old, edited(p.tree().tree(), old.edits)));
        if self.deadline.is_some_and(|d| d.expired()) {
            return Err(ParseError::Stopped);
        }
        // Reserve the parent's slot before visiting its children.
        self.remaining -= 1;
        let tree = parse::parse(
            self.parser,
            self.text,
            previous.as_ref().map(|(_, _, tree)| tree),
            self.cancel,
            self.deadline,
        )?;
        let tree = SyntaxTree::new(
            tree,
            target.language,
            self.version,
            self.text.clone(),
            &target.grammar,
        );
        let highlights = self.highlights(&tree, &target.queries, span.clone());
        let key = Key {
            depth,
            language: target.language,
            pattern,
            span,
        };
        let layer = InjectionLayer {
            parsed: tree.shared(),
            parsed_at: (key.span.start, start),
            text: self.text.clone(),
            version: self.version,
            grammar: tree.grammar_serial(),
            tree: OnceLock::from(tree),
            queries: target.queries,
            sites: sites.into(),
            ranges: ranges.into(),
            shift: 0,
            key,
            combined,
            parent: level.key.clone(),
            highlights,
        };
        if depth < MAX_DEPTH {
            let inner = Level {
                tree: layer.tree(),
                queries: &layer.queries,
                parent_queries: Some(level.queries),
                clip: Some(&layer.ranges),
                depth: depth + 1,
                key: Some(layer.key.clone()),
            };
            match &previous {
                Some((previous, old, edited)) => {
                    let changed = layer_changes(edited, layer.parsed.as_ref(), old.changed, &layer.key.span);
                    self.update_level(&inner, Some(&previous.key), &changed, old)?;
                }
                None => self.add(&inner, None)?,
            }
        }
        self.layers.push(layer);
        Ok(())
    }

    fn highlights(
        &mut self,
        tree: &SyntaxTree,
        queries: &QuerySet,
        span: Range<usize>,
    ) -> Option<Arc<[LayerSpan]>> {
        let query = queries.get(QueryKind::Highlights)?;
        highlight::layer_spans(&mut self.cursor, tree, query, span, &mut self.scratch)
    }

    fn sites(&mut self, level: &Level<'_>, regions: Option<&[Range<usize>]>) -> Result<Sites, ParseError> {
        let Some(query) = level.queries.get(QueryKind::Injections) else {
            return Ok(Sites::default());
        };
        let everything = 0..usize::MAX;
        let mut wanted: Vec<Wanted> = Vec::new();
        // The last pattern wins for identical ranges, so a fence's info string overrides its shebang.
        let mut at: HashMap<Vec<Range<usize>>, usize> = HashMap::new();
        let mut matches = 0usize;
        let Self {
            text,
            resolver,
            cancel,
            cursor,
            ..
        } = self;
        for region in regions.unwrap_or(std::slice::from_ref(&everything)) {
            let flow = query.for_each_match(cursor, level.tree.root(), text, region.clone(), |m| {
                matches += 1;
                if matches.is_multiple_of(POLL_EVERY) && cancel.is_cancelled() {
                    return ControlFlow::Break(());
                }
                let Some(mut next) = site(text, *resolver, level, query, m) else {
                    return ControlFlow::Continue(());
                };
                if let Some(clip) = level.clip {
                    next.site.content = intersect(&next.site.content, clip);
                }
                if next.site.content.is_empty() {
                    return ControlFlow::Continue(());
                }
                match at.get(&next.site.content) {
                    Some(&i) if wanted[i].pattern < next.pattern => wanted[i] = next,
                    Some(_) => {}
                    None => {
                        at.insert(next.site.content.clone(), wanted.len());
                        wanted.push(next);
                    }
                }
                ControlFlow::Continue(())
            });
            if flow.is_break() {
                return Err(ParseError::Cancelled);
            }
        }
        Ok(Sites { wanted, at })
    }

    /// Record pending sites only once they have won against any retained layers.
    fn resolve_sites(&mut self, level: &Level<'_>, sites: Sites) -> Vec<Found> {
        let mut found = Vec::with_capacity(sites.wanted.len());
        for w in sites.wanted {
            match w.language {
                Injected::Retained => {}
                Injected::Ready(target) => found.push(Found {
                    target,
                    pattern: w.pattern,
                    combined: w.combined,
                    site: w.site,
                }),
                Injected::Pending(name) => self.pending.push(PendingSite {
                    name,
                    extent: w.site.extent,
                    depth: level.depth,
                    parent: level.key.clone(),
                }),
            }
        }
        found
    }

    /// Count line breaks from the last included byte, since a site may end with a newline.
    fn adjacent(&self, a: &Range<usize>, b: &Range<usize>) -> bool {
        let from = a.end.saturating_sub(1);
        if b.start <= from {
            return true;
        }
        let row = |p: usize| self.text.to_line_col(p, ColumnUnit::Byte).0;
        row(b.start) <= row(from) + 1
    }

    fn poll(&self) -> Result<(), ParseError> {
        if self.cancel.is_cancelled() {
            Err(ParseError::Cancelled)
        } else {
            Ok(())
        }
    }
}

fn site(
    text: &Text,
    resolver: &dyn InjectionResolver,
    level: &Level<'_>,
    query: &LangQuery,
    m: &Match<'_>,
) -> Option<Wanted> {
    let names = query.query().capture_names();
    let properties = query.query().property_settings(m.pattern);
    let property = |key: &str| properties.iter().find(|p| &*p.key == key);
    let combined = property("injection.combined").is_some();
    let include = if property("injection.include-children").is_some() {
        Include::All
    } else if property("injection.include-unnamed-children").is_some() {
        Include::Unnamed
    } else {
        Include::None
    };
    let mut language: Option<String> = property("injection.language")
        .and_then(|p| p.value.as_deref())
        .map(str::to_owned);
    let mut content = Vec::new();
    let mut extent: Option<Range<usize>> = None;
    let mut scratch = String::new();
    let len = text.len();
    for capture in &m.captures {
        // `#offset!` may move a range past the end of the text.
        let r = capture.range.start.min(len)..capture.range.end.min(len);
        extent = Some(extent.map_or(r.clone(), |e| e.start.min(r.start)..e.end.max(r.end)));
        match names.get(capture.index as usize).copied() {
            Some("injection.language") => {
                let name = crate::query::predicates::node_text(text, r, &mut scratch);
                language = Some(name.trim().to_owned());
            }
            Some("injection.content") => content_ranges(capture.node, r, include, &mut content),
            Some("injection.shebang") if language.is_none() => {
                let first = crate::query::predicates::node_text(text, r, &mut scratch);
                language = shebang_language(first.lines().next().unwrap_or_default());
            }
            _ => {}
        }
    }
    let extent = extent.unwrap_or_default();
    let self_language = if property("injection.self").is_some() {
        Some(level.queries)
    } else if property("injection.parent").is_some() {
        Some(level.parent_queries?)
    } else {
        None
    };
    let language = match (self_language, language) {
        (Some(queries), _) => Injected::Ready(Target {
            language: queries.language(),
            grammar: queries.grammar().clone(),
            queries: queries.clone(),
        }),
        (None, Some(name)) if !name.is_empty() => match resolver.resolve(&name) {
            Resolution::Ready(target) => Injected::Ready(target),
            Resolution::Pending => Injected::Pending(name.into()),
            Resolution::Unavailable | Resolution::Unknown => return None,
        },
        _ => return None,
    };
    let content = merge(content);
    if content.is_empty() {
        return None;
    }
    Some(Wanted {
        language,
        pattern: m.pattern,
        combined,
        site: Site { extent, content },
    })
}

#[derive(Default)]
struct Sites {
    wanted: Vec<Wanted>,
    at: HashMap<Vec<Range<usize>>, usize>,
}

impl Sites {
    /// An edited capture (such as a macro name) can change the winning pattern
    /// without touching the injected text. Keep only the later pattern.
    fn displaces(&mut self, key: &Key, content: &[Range<usize>]) -> bool {
        let Some(i) = self.at.remove(content) else {
            return false;
        };
        let fresh = &mut self.wanted[i];
        if fresh.pattern > key.pattern
            || (fresh.pattern == key.pattern
                && !matches!(&fresh.language, Injected::Ready(t) if t.language == key.language))
        {
            return true;
        }
        fresh.language = Injected::Retained;
        false
    }
}

struct Wanted {
    language: Injected,
    pattern: usize,
    combined: bool,
    site: Site,
}

enum Injected {
    Ready(Target),
    Pending(Arc<str>),
    /// A retained layer already covers this content.
    Retained,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Include {
    /// By default only the text between child nodes belongs to the injection.
    None,
    Unnamed,
    All,
}

fn content_ranges(node: Node<'_>, range: Range<usize>, include: Include, out: &mut Vec<Range<usize>>) {
    let mut at = range.start;
    if include != Include::All {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if include == Include::Unnamed && !child.is_named() {
                continue;
            }
            let r = child.byte_range();
            let end = r.start.min(range.end);
            if end > at {
                out.push(at..end);
            }
            at = at.max(r.end);
        }
    }
    if at < range.end {
        out.push(at..range.end);
    }
}

fn shebang_language(line: &str) -> Option<String> {
    let program = crate::detect::interpreter(line)?;
    let name = program.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    (!name.is_empty()).then(|| name.to_owned())
}

pub(crate) fn ts_ranges(text: &Text, ranges: &[Range<usize>]) -> Vec<tree_sitter::Range> {
    ranges
        .iter()
        .map(|r| tree_sitter::Range {
            start_byte: r.start,
            end_byte: r.end,
            start_point: point_at(text, r.start),
            end_point: point_at(text, r.end),
        })
        .collect()
}

fn layer_changes(old: &Tree, new: &Tree, edited: &[Range<usize>], span: &Range<usize>) -> Vec<Range<usize>> {
    let mut changed: Vec<Range<usize>> = old
        .changed_ranges(new)
        .map(|r| r.start_byte..r.end_byte)
        .collect();
    changed.extend(
        edited
            .iter()
            .filter(|c| c.start <= span.end && span.start <= c.end)
            .cloned(),
    );
    widened(merge(changed))
}

/// Widen by one byte on either side so a deletion's empty range touches adjacent nodes.
fn widened(changed: Vec<Range<usize>>) -> Vec<Range<usize>> {
    merge(
        changed
            .into_iter()
            .map(|c| c.start.saturating_sub(1)..c.end.saturating_add(1))
            .collect(),
    )
}

fn touches(changed: &[Range<usize>], r: &Range<usize>) -> bool {
    let i = changed.partition_point(|c| c.end <= r.start);
    changed.get(i).is_some_and(|c| c.start < r.end.max(r.start + 1))
}

/// Both inputs must be sorted and disjoint.
fn intersect(a: &[Range<usize>], b: &[Range<usize>]) -> Vec<Range<usize>> {
    let (Some(first), Some(last)) = (a.first(), a.last()) else {
        return Vec::new();
    };
    let from = b.partition_point(|r| r.end <= first.start);
    let to = b.partition_point(|r| r.start < last.end);
    let b = &b[from..to.max(from)];
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let (start, end) = (a[i].start.max(b[j].start), a[i].end.min(b[j].end));
        if start < end {
            out.push(start..end);
        }
        if a[i].end < b[j].end {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

fn shift(r: &Range<usize>, delta: isize) -> Range<usize> {
    r.start.saturating_add_signed(delta)..r.end.saturating_add_signed(delta)
}

fn span_of(ranges: &[Range<usize>]) -> Range<usize> {
    match (ranges.first(), ranges.last()) {
        (Some(first), Some(last)) => first.start..last.end,
        _ => 0..0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_node_several_patterns_inject_is_injected_once_as_the_last_says() {
        // C++'s injections query inherits C's, which comes first: both inject a macro body.
        let languages = Arc::new(Languages::builtin().expect("built-in languages"));
        let grammars = Grammars::new(crate::GrammarConfig::new(
            None,
            Arc::new(crate::grammar::dynamic::LocalRunner),
        ));
        let queries = Arc::new(Queries::new(crate::query::QueryFiles::embedded()));
        let def = |name: &str| {
            let id = languages.by_name(name).expect("built in");
            languages.get(id).expect("built in")
        };
        let cpp = def("cpp");
        let text = Text::from("#define TWICE(x) ((x) + (x))\nint y = TWICE(1);\n");
        let parse = || {
            let grammar = grammars
                .load(cpp.grammar.as_ref().expect("a grammar"))
                .expect("loads");
            let mut job = crate::ParseJob::new(cpp.id, grammar, text.clone(), Version(1));
            job.injections = Some(crate::parse::InjectionSetup {
                queries: queries.prepare(&cpp, &grammars).expect("compiles"),
                resolver: Arc::new(LoadedLanguages {
                    languages: languages.clone(),
                    grammars: grammars.clone(),
                    queries: queries.clone(),
                }),
            });
            crate::run_parse(job, &CancelToken::never()).expect("the parse ends")
        };
        // C is not prepared. The C++ pattern wins, so the parse need not request C's preparation.
        let first = parse();
        assert!(first.pending.is_empty(), "{:?}", first.pending);
        let layers = first.parsed.injections.layers();
        assert_eq!(layers.len(), 1);
        assert_eq!(layers[0].tree().language(), cpp.id);
        let body: Vec<String> = layers[0]
            .ranges()
            .map(|r| text.slice(r).to_cow().trim().to_owned())
            .collect();
        assert_eq!(body, ["((x) + (x))"]);
        queries.prepare(&def("c"), &grammars).expect("compiles");
        let second = parse();
        let languages: Vec<LanguageId> = second
            .parsed
            .injections
            .layers()
            .iter()
            .map(|l| l.tree().language())
            .collect();
        assert_eq!(languages, [cpp.id]);
    }
}
