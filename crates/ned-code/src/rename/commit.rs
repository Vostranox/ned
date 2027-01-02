// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Apply text edits to existing files atomically in one core turn. File operations follow
//! in order and can fail partway through. Their task holds the edit lock until buffers
//! reflect the disk changes, even if the caller stops waiting.

use std::borrow::Cow;
use std::cell::RefCell;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::try_join;
use ned_base::{BufferId, CancelToken, Deferred, Prio, Version};
use ned_core::edit::commit::commit_buffer;
use ned_core::edit::{Caps, Origin, check_prepared};
use ned_core::files::FileBinding;
use ned_core::files::revert::{RevertOpts, revert};
use ned_core::files::save::{WriteTurn, write_turns};
use ned_core::files::{sync, visit};
use ned_core::runtime::TaskScope;
use ned_core::syntax::languages::language_def;
use ned_core::{AsyncCx, CmdError, CmdResult, Cx, Editor};
use ned_lang::LanguageDef;
use ned_lang::syntax::{CharCursor, Overrides, PpssCache, Syntax};
use ned_lsp::PositionEncoding;
use ned_platform::fs::{FileKind, Vfs, if_present};
use ned_text::{ChangeSet, PreparedChange, Text};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::{SmallVec, smallvec};
use tokio::sync::{OwnedMutexGuard, oneshot};
use xxhash_rust::xxh3::xxh3_128;

use super::plan::{self, Kind, Name, Operation, Planned, Step, StepError, below, folded};
use super::world::{self, bound, target_changed};
use super::{Rename, Stops};
use crate::actions::ActionDocument;
use crate::attach::{self, Synced};
use crate::definitions::constituent;
use crate::util::apply_edits;

/// Typing during preparation can invalidate the result. Bound retries if typing continues.
const RETRIES: usize = 3;

pub(super) enum Failure {
    Refused(StepError),
    Partial(StepError),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Progress {
    Pending,
    Done,
    /// Skipped, or text edits that change nothing.
    Nothing,
}

pub(super) struct Edited {
    pub(super) path: PathBuf,
    pub(super) edits: Vec<usize>,
    pub(super) source: Source,
}

impl Edited {
    /// Only a buffer in the snapshot can skip the prompt.
    pub(super) fn opens(&self) -> bool {
        matches!(self.source, Source::Disk { visitor: None, .. })
    }
}

#[derive(Clone)]
pub(super) enum Source {
    Document {
        buffer: BufferId,
        attachment: (u64, u64),
        binding: Arc<FileBinding>,
        base: Synced,
        disk_hash: Option<u128>,
    },
    /// `hash` is `None` if the file did not exist.
    Disk {
        hash: Option<u128>,
        visitor: Option<(BufferId, Arc<FileBinding>)>,
    },
}

impl Source {
    pub(super) fn is_there(&self, ed: &Editor) -> bool {
        match self {
            Self::Document {
                buffer,
                attachment,
                binding,
                ..
            } => attach::attachment(ed, *buffer) == Some(*attachment) && bound(ed, *buffer, binding),
            Self::Disk { visitor, .. } => visitor
                .as_ref()
                .is_none_or(|(buffer, binding)| bound(ed, *buffer, binding)),
        }
    }
}

/// A rebase handles typing. A reopened document or changed disk snapshot invalidates the edit.
enum Guard {
    Document {
        attachment: (u64, u64),
    },
    Disk {
        hash: Option<u128>,
        language: Option<Arc<LanguageDef>>,
    },
}

struct Target {
    buffer: BufferId,
    binding: Arc<FileBinding>,
    edits: Vec<usize>,
    base: (Text, Version),
    guard: Guard,
    change: Option<Arc<ChangeSet>>,
    changing: Vec<usize>,
    /// `change` applies to `base`. This version accounts for typing since then.
    prepared: Option<PreparedChange>,
}

pub(super) struct Run {
    pub(super) core: AsyncCx,
    pub(super) action: Option<Rc<ActionDocument>>,
    pub(super) ordered: bool,
    pub(super) encoding: PositionEncoding,
    pub(super) rename: Option<Rename>,
    pub(super) stops: Stops,
    /// Cancel queued pool work when the last waiter leaves.
    pub(super) alive: CancelToken,
    pub(super) steps: Arc<Deferred<Vec<Planned>>>,
    pub(super) spellings: RefCell<Spellings>,
    pub(super) checks: world::Checks,
}

#[derive(Clone, Copy)]
enum Check<'a> {
    Disk(&'a Spelling<'a>),
    Document(&'a Spelling<'a>),
}

/// Each step uses positions in the text left by the previous steps.
fn compose(
    text: &Text,
    encoding: PositionEncoding,
    steps: &[Planned],
    edits: &[usize],
    rename: Option<Check<'_>>,
    language: Option<&LanguageDef>,
) -> Result<(Option<ChangeSet>, Vec<usize>), StepError> {
    let mut after = text.clone();
    let mut whole: Option<ChangeSet> = None;
    let mut changing = Vec::new();
    for &i in edits {
        let Step::Edit { path, edits, version } = &steps[i].step else {
            continue;
        };
        // Cursor lookups clamp bad positions. Edits must name exact character boundaries.
        for edit in edits.iter() {
            if encoding.edit_range(&after, edit.range).is_none() {
                return Err((i, target_changed(path)));
            }
        }
        if let Some(Check::Disk(rename)) = rename {
            let cache = PpssCache::default();
            let overrides = Overrides::new();
            let syntax = Syntax::new(&after, super::syntax(language), &overrides, &cache);
            for edit in edits.iter() {
                let at = encoding.byte_range(&after, edit.range);
                if !at.is_empty() && !rename.matches(&syntax, at, &edit.new_text, language) {
                    return Err((i, target_changed(path)));
                }
            }
        } else if let Some(Check::Document(rename)) = rename
            && version.is_none()
        {
            for edit in edits.iter().filter(|edit| edit.new_text == rename.new) {
                let at = encoding.byte_range(&after, edit.range);
                if rename.stray(&after.slice(at).to_cow()) {
                    return Err((i, plan::another_version(path)));
                }
            }
        }
        let change = apply_edits(&mut after, encoding, edits).map_err(|err| (i, err))?;
        if change.is_empty() {
            continue;
        }
        whole = Some(whole.map_or_else(|| change.clone(), |whole| whole.compose(&change)));
        changing.push(i);
    }
    if whole.is_some() && after == *text {
        return Ok((None, Vec::new()));
    }
    Ok((whole, changing))
}

fn javascript(language: Option<&LanguageDef>) -> bool {
    language.is_some_and(|def| matches!(&*def.name, "javascript" | "typescript" | "tsx"))
}

struct Spelling<'a> {
    old: Cow<'a, str>,
    new: &'a str,
    separate_dollar: bool,
}

/// Symbol motion spans some separators. Keep all other constituents, including
/// the dot in R's `data.frame` and the question mark in Clojure's `empty?`.
fn whole_name(
    chars: &CharCursor<'_>,
    language: Option<&LanguageDef>,
    name: Range<usize>,
    skip_dollar: bool,
) -> bool {
    let separators = match language.map(|def| &*def.name) {
        Some("java" | "kotlin" | "c-sharp" | "dart" | "swift") => "@",
        Some("clojure") => "/",
        Some("vue" | "svelte") => ".:",
        Some("css" | "scss") => ".#@",
        _ => "",
    };
    let table = &super::syntax(language).table;
    let part = |c: char| constituent(table, c) && !separators.contains(c);
    let start = if skip_dollar && chars.before(name.start) == Some('$') {
        name.start - 1
    } else {
        name.start
    };
    !chars.before(start).is_some_and(part) && !chars.at(name.end).is_some_and(part)
}

impl Rename {
    /// The server can narrow a qualified symbol at point, but an edit of a
    /// whole expression must never widen the name we look for on disk.
    fn spelling(&self, encoding: PositionEncoding, origin: Option<&Step>) -> Spelling<'_> {
        let chars = CharCursor::new(&self.text);
        let language = self.language.as_deref();
        let syntax = super::syntax(language);
        let mut symbol = super::symbol_range(&chars, self.at, syntax, self.text.len());
        let mut separate_dollar = false;
        if let Some(Step::Edit { edits, .. }) = origin {
            let run = encoding.range(&self.text, symbol.clone());
            for edit in edits.iter() {
                let range = edit.range;
                if range == run {
                    break;
                }
                if range.start < run.start || range.end > run.end || range.start >= range.end {
                    continue;
                }
                let name = encoding.byte_range(&self.text, range);
                // Point can be on a leading sigil, as in @Marker or $value.
                if name.start > chars.next(self.at) || name.end < self.at {
                    continue;
                }
                let sigil = !javascript(language)
                    && name.start == symbol.start + 1
                    && chars.at(symbol.start) == Some('$');
                if encoding.range(&self.text, name.clone()) == range
                    && whole_name(&chars, language, name.clone(), sigil)
                {
                    symbol = name;
                    separate_dollar = sigil;
                    break;
                }
            }
        }
        Spelling {
            old: self.text.slice(symbol).to_cow(),
            new: &self.new,
            separate_dollar,
        }
    }
}

impl Spelling<'_> {
    /// Open documents can have aliases, shorthand expansions and partial edits.
    /// Only a bare substitution of an unrelated name indicates a stale position.
    fn stray(&self, before: &str) -> bool {
        if before == self.old.as_ref() {
            return false;
        }
        let normalize = |s: &str| s.replace(['_', '-'], "").to_lowercase();
        let old = normalize(&self.old);
        let name = normalize(before);
        !name.contains(&old) && !old.contains(&name)
    }

    fn matches(
        &self,
        syntax: &Syntax<'_>,
        at: Range<usize>,
        replacement: &str,
        language: Option<&LanguageDef>,
    ) -> bool {
        let old = &*self.old;
        if old.is_empty() {
            return false;
        }
        let chars = syntax.chars();
        let before = syntax.text().slice(at.clone()).to_cow();
        let whole = |name| whole_name(chars, language, name, self.separate_dollar);
        if before == old {
            return whole(at.clone())
                && (replacement == self.new
                    || (javascript(language) && self.expansion(syntax, at, replacement)));
        }
        if before == replacement {
            return false;
        }
        // A wider edit can leave unrelated occurrences alone. If one spelling
        // prefixes the other, keep both readings until the surrounding bytes decide.
        let mut tails: SmallVec<[&str; 2]> = smallvec![replacement];
        let mut from = 0;
        for (offset, _) in before.match_indices(old) {
            let pos = at.start + offset;
            if !whole(pos..pos + old.len()) {
                continue;
            }
            let mut next: SmallVec<[&str; 2]> = SmallVec::new();
            for tail in tails {
                if let Some(rest) = tail.strip_prefix(&before[from..offset]) {
                    next.extend(rest.strip_prefix(old));
                    next.extend(rest.strip_prefix(self.new));
                }
            }
            if next.is_empty() {
                return false;
            }
            // Every substitution changes the length by the same amount, so
            // equal offsets in the replacement are adjacent.
            next.dedup_by_key(|tail| tail.len());
            tails = next;
            from = offset + old.len();
        }
        let suffix = &before[from..];
        tails.contains(&suffix)
    }

    /// TypeScript can keep the public name on either side of a rename.
    fn expansion(&self, syntax: &Syntax<'_>, at: Range<usize>, replacement: &str) -> bool {
        let (left, right, alias) = if let Some((left, right)) = replacement.split_once(':') {
            (left.trim_end(), right.trim_start(), false)
        } else if let Some((left, right)) = replacement.split_once(" as ") {
            (left.trim_end(), right.trim_start(), true)
        } else {
            return false;
        };
        let old = &*self.old;
        ((left == old && right == self.new) || (left == self.new && right == old))
            && shorthand_context(syntax, at, alias)
    }
}

/// The index can predate our first snapshot. Require a bare list member and
/// distinguish named imports and exports from object literals and patterns.
fn shorthand_context(syntax: &Syntax<'_>, at: Range<usize>, alias: bool) -> bool {
    let state = syntax.ppss(at.start);
    let Some(open) = state.innermost_start else {
        return false;
    };
    if state.in_string_or_comment() || syntax.char_at(open) != Some('{') {
        return false;
    }
    let previous = |from| {
        let end = syntax.forward_comment(from, -i64::MAX).0;
        let mut start = end;
        let part = |c| constituent(&syntax.def().table, c);
        while syntax.chars().before(start).is_some_and(part) {
            start = syntax.prev(start);
        }
        if start == end {
            start = syntax.prev(end);
        }
        (start, syntax.text().slice(start..end).to_cow())
    };
    let (start, mut left) = previous(at.start);
    if alias && left == "type" {
        left = previous(start).1;
    }
    let right = syntax.char_at(syntax.forward_comment(at.end, i64::MAX).0);
    if !matches!(&*left, "{" | ",") || !matches!(right, Some(',' | '}')) {
        return false;
    }
    let (start, token) = previous(open);
    match &*token {
        "import" | "export" => alias,
        "type" if matches!(&*previous(start).1, "import" | "export") => alias,
        "," if previous(previous(start).0).1 == "import" => alias,
        "" | "=" | "(" | "[" | "," | ":" | "?" => !alias,
        "return" | "yield" | "throw" | "default" | "const" | "let" | "var" => !alias,
        _ => false,
    }
}

pub(super) fn disk_base(
    ed: &mut Editor,
    buffer: BufferId,
    path: &Path,
    hash: Option<u128>,
) -> Result<(Text, Version), CmdError> {
    ed.flush(buffer);
    let changed = || target_changed(path);
    let b = ed.buffers.get(buffer).ok_or_else(changed)?;
    let sync = sync::state(ed, buffer).ok_or_else(changed)?;
    let loaded = sync.conflict().is_none() && !sync.is_raw() && sync.fingerprint() == hash;
    if b.modified() || !loaded || sync.base() != b.text() {
        return Err(changed());
    }
    Ok((b.text().clone(), b.version()))
}

impl Target {
    fn new(
        buffer: BufferId,
        binding: Arc<FileBinding>,
        edits: Vec<usize>,
        base: (Text, Version),
        guard: Guard,
    ) -> Self {
        Self {
            buffer,
            binding,
            edits,
            base,
            guard,
            change: None,
            changing: Vec::new(),
            prepared: None,
        }
    }

    fn first(&self) -> usize {
        self.edits.first().copied().unwrap_or_default()
    }

    /// `Ok(true)` means the change still needs preparation.
    fn check(&self, ed: &mut Editor) -> Result<bool, CmdError> {
        let changed = || target_changed(&self.binding.path);
        ed.flush(self.buffer);
        let same = match self.guard {
            Guard::Document { attachment } => attach::attachment(ed, self.buffer) == Some(attachment),
            Guard::Disk { hash, .. } => sync::state(ed, self.buffer)
                .is_some_and(|sync| sync.fingerprint() == hash && sync.conflict().is_none()),
        };
        if !same || !bound(ed, self.buffer, &self.binding) {
            return Err(changed());
        }
        let Some(prepared) = &self.prepared else {
            return Ok(self.change.is_some());
        };
        let version = ed.buffers.get(self.buffer).map(|b| b.version());
        if version != Some(prepared.base) {
            return Ok(true);
        }
        check_prepared(ed, self.buffer, prepared).map_err(|err| CmdError::user(err.to_string()))?;
        Ok(false)
    }
}

impl Run {
    pub(super) async fn carry_out(
        mut self,
        files: Vec<Edited>,
        operations: Vec<Operation>,
        turn: OwnedMutexGuard<()>,
    ) -> Result<usize, Failure> {
        let skipped = self.steps.iter().map(|step| step.skipped);
        let mut progress: Vec<Progress> = skipped
            .map(|skipped| {
                if skipped {
                    Progress::Nothing
                } else {
                    Progress::Pending
                }
            })
            .collect();
        let edited = self
            .edit(files, &operations, &mut progress)
            .await
            .map_err(Failure::Refused)?;
        // Further text edits apply only to files created by this operation.
        self.rename = None;
        self.checks.keep_deletions();
        let Some(first) = operations.first().map(|operation| operation.step) else {
            return Ok(edited);
        };
        let core = self.core.clone();
        let (answer, answered) = oneshot::channel();
        core.spawn(TaskScope::Detached, "lsp.file_operations", async move {
            let done = self.operate(operations, progress).await.map(|()| edited);
            drop(turn);
            let _ = answer.send(done);
        });
        answered.await.unwrap_or_else(|_| {
            let broken = CmdError::user("The file operations broke off");
            Err(Failure::Partial((first, broken)))
        })
    }

    /// Apply edits to a newly created file before the next operation can move or delete it.
    async fn operate(&self, operations: Vec<Operation>, mut progress: Vec<Progress>) -> Result<(), Failure> {
        for Operation { step, kind } in operations {
            let failed = |(i, err): StepError, progress: &[Progress]| {
                Failure::Partial((i, step_failure(&self.steps, progress, i, &err)))
            };
            let ran = self.run(&kind).await;
            ran.map_err(|err| failed((step, err), &progress))?;
            progress[step] = Progress::Done;
            if let Kind::Create { path, edits } = kind
                && !edits.is_empty()
            {
                let source = Source::Disk {
                    hash: Some(xxh3_128(&[])),
                    visitor: None,
                };
                let made = vec![Edited { path, edits, source }];
                let edited = self.edit(made, &[], &mut progress).await;
                edited.map_err(|err| failed(err, &progress))?;
            }
        }
        Ok(())
    }

    async fn edit(
        &self,
        files: Vec<Edited>,
        operations: &[Operation],
        progress: &mut [Progress],
    ) -> Result<usize, StepError> {
        let first = files.first().and_then(|file| file.edits.first().copied());
        let first = first
            .or_else(|| operations.first().map(|op| op.step))
            .unwrap_or_default();
        let at_first = |err: CmdError| (first, err);
        let prepared = self.stops.until(async {
            let mut targets = self.targets(files).await?;
            self.compose_all(&mut targets, operations).await?;
            Ok::<_, StepError>(targets)
        });
        let mut targets = Deferred::new(prepared.await.map_err(at_first)??);
        self.commit(&mut targets, operations, first).await?;
        // The plan groups edits under the original name, including edits after a move.
        let mut changed: FxHashSet<_> = operations
            .iter()
            .map(|op| self.steps[op.step].step.path())
            .collect();
        for target in targets.iter() {
            if !target.changing.is_empty() {
                changed.insert(target.binding.path.as_path());
            }
            for &i in &target.edits {
                progress[i] = if target.changing.contains(&i) {
                    Progress::Done
                } else {
                    Progress::Nothing
                };
            }
        }
        Ok(changed.len())
    }

    /// Different paths can resolve to the same buffer and must share a target.
    async fn targets(&self, files: Vec<Edited>) -> Result<Vec<Target>, StepError> {
        let mut targets: Vec<Target> = Vec::with_capacity(files.len());
        let mut places: FxHashMap<BufferId, usize> = FxHashMap::default();
        for file in files {
            let path = file.path.clone();
            let first = file.edits.first().copied().unwrap_or_default();
            let target = self.target(file).await.map_err(|err| (first, err))?;
            // Only documentChanges may index into the result of a preceding edit.
            if !self.ordered && target.edits.len() > 1 {
                return Err((first, target_changed(&path)));
            }
            if let Some(&place) = places.get(&target.buffer) {
                let other = &mut targets[place];
                if !self.ordered || other.base.0 != target.base.0 {
                    return Err((first, target_changed(&path)));
                }
                other.edits.extend(target.edits);
                other.edits.sort_unstable();
                continue;
            }
            places.insert(target.buffer, targets.len());
            targets.push(target);
        }
        Ok(targets)
    }

    async fn target(&self, file: Edited) -> Result<Target, CmdError> {
        let Edited { path, edits, source } = file;
        let (hash, visitor) = match source {
            Source::Document {
                buffer,
                attachment,
                binding,
                base,
                ..
            } => {
                let base = (base.text, base.version);
                let guard = Guard::Document { attachment };
                return Ok(Target::new(buffer, binding, edits, base, guard));
            }
            Source::Disk { hash, visitor } => (hash, visitor),
        };
        let (buffer, known) = match (visitor, hash) {
            (Some((buffer, binding)), _) => {
                let loaded = visit::wait_loaded(&self.core, buffer, &self.alive).await;
                loaded.map_err(|_| target_changed(&path))?;
                (buffer, Some(binding))
            }
            (None, Some(_)) => (visit::find_existing(&self.core, &path, &self.alive).await?, None),
            (None, None) => (visit::find_noselect(&self.core, &path, &self.alive).await?, None),
        };
        self.core.update(|cx| {
            let ed = cx.editor();
            let base = disk_base(ed, buffer, &path, hash)?;
            let found = || ed.buffers.get(buffer)?.file.clone().map(Arc::new);
            let binding = known.or_else(found).filter(|binding| bound(ed, buffer, binding));
            let binding = binding.ok_or_else(|| target_changed(&path))?;
            // Remote clocks need not agree with ours. Check the spelling on every host.
            if let Some(rename) = &self.rename
                && !ned_platform::fs::ssh::is_remote(&path)
                && let Some(modified) = binding.stat.as_ref().and_then(|s| s.mtime.max(s.entry_time))
                && modified >= rename.started
            {
                return Err(target_changed(&path));
            }
            let language = language_def(ed, buffer);
            Ok(Target::new(
                buffer,
                binding,
                edits,
                base,
                Guard::Disk { hash, language },
            ))
        })?
    }

    async fn compose_all(&self, targets: &mut [Target], operations: &[Operation]) -> Result<(), StepError> {
        let rename = self.rename.clone();
        let origin = rename.as_ref().and_then(|r| {
            let target = targets
                .iter()
                .find(|t| t.buffer == r.buffer && t.base.0.stamp() == r.text.stamp())?;
            target.edits.first().copied()
        });
        let work: Vec<_> = targets
            .iter()
            .map(|target| {
                let (disk, language) = match &target.guard {
                    Guard::Disk { language, .. } => (true, language.clone()),
                    Guard::Document { .. } => (false, None),
                };
                (target.base.0.clone(), target.edits.clone(), disk, language)
            })
            .collect();
        let creations: Vec<_> = operations
            .iter()
            .filter_map(|op| match &op.kind {
                Kind::Create { edits, .. } if !edits.is_empty() => Some(edits.clone()),
                _ => None,
            })
            .collect();
        let (steps, encoding) = (Arc::clone(&self.steps), self.encoding);
        let composed = self
            .pool(move || {
                // A create starts empty. Validate its entire edit sequence before any file can be lost.
                for edits in creations {
                    let _ = compose(&Text::new(), encoding, &steps, &edits, None, None)?;
                }
                let old = rename
                    .as_ref()
                    .map(|r| r.spelling(encoding, origin.map(|i| &steps[i].step)));
                work.iter()
                    .map(|(text, edits, disk, language)| {
                        let language = language
                            .as_deref()
                            .or_else(|| rename.as_ref()?.language.as_deref());
                        compose(
                            text,
                            encoding,
                            &steps,
                            edits,
                            old.as_ref().map(|name| {
                                if *disk {
                                    Check::Disk(name)
                                } else {
                                    Check::Document(name)
                                }
                            }),
                            language,
                        )
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .await
            .map_err(|err| (targets.first().map_or(0, Target::first), err))??;
        for (target, (change, changing)) in targets.iter_mut().zip(composed) {
            target.change = change.map(Arc::new);
            target.changing = changing;
        }
        Ok(())
    }

    async fn pool<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, CmdError> {
        let pool = &self.core.services().cpu;
        Ok(pool
            .run(Prio::Interactive, self.alive.clone(), move |_| work())
            .await?)
    }

    async fn rebase(&self, targets: &mut [Target], stale: &[usize]) -> Result<(), StepError> {
        let mut work = Vec::with_capacity(stale.len());
        for &place in stale {
            let target = &targets[place];
            let Some(change) = target.change.clone() else {
                continue;
            };
            let changed = || target_changed(&target.binding.path);
            let now = self
                .core
                .update(|cx| {
                    let ed = cx.editor();
                    ed.flush(target.buffer);
                    let b = ed.buffers.get(target.buffer).ok_or_else(changed)?;
                    let since = if b.version() == target.base.1 {
                        // An unedited buffer has no version in its change log.
                        ChangeSet::empty(b.text().len())
                    } else {
                        b.changes().since(target.base.1).ok_or_else(changed)?
                    };
                    Ok::<_, CmdError>((b.text().clone(), b.version(), since))
                })
                .map_err(CmdError::from)
                .and_then(|now| now)
                .map_err(|err| (target.first(), err))?;
            work.push((place, change, now));
        }
        let moved = self
            .pool(move || {
                work.into_iter()
                    .map(|(place, change, (text, version, since))| {
                        let change = crate::format::rebase_all(&change, &since);
                        let prepared =
                            change.map(|change| PreparedChange::from_edits(&text, version, change));
                        (place, prepared)
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .map_err(|err| (stale.first().map_or(0, |place| targets[*place].first()), err))?;
        for (place, prepared) in moved {
            let target = &mut targets[place];
            let Some(prepared) = prepared else {
                return Err((target.first(), target_changed(&target.binding.path)));
            };
            target.prepared = Some(prepared);
        }
        Ok(())
    }

    async fn commit(
        &self,
        targets: &mut [Target],
        operations: &[Operation],
        first: usize,
    ) -> Result<(), StepError> {
        let mut stale: Vec<usize> = (0..targets.len()).collect();
        for _ in 0..=RETRIES {
            let prepared = self.stops.until(async {
                self.rebase(targets, &stale).await?;
                self.checks.disk(&self.core, operations).await?;
                self.learn(operations.iter().map(|operation| &operation.kind))
                    .await
                    .map_err(|err| (first, err))
            });
            // Do not yield between the final check and the core update.
            prepared.await.map_err(|err| (first, err))??;
            let turn = self.core.update(|cx| {
                self.stops.check().map_err(|err| (first, err))?;
                if let Some(action) = &self.action {
                    action.check(cx.editor()).map_err(|err| (first, err))?;
                }
                stale.clear();
                for (place, target) in targets.iter().enumerate() {
                    if target.check(cx.editor()).map_err(|err| (target.first(), err))? {
                        stale.push(place);
                    }
                }
                self.checks.buffers(cx.editor())?;
                allowed(cx.editor(), operations, &self.spellings.borrow())?;
                if stale.is_empty() {
                    apply(cx, targets)?;
                }
                Ok::<_, StepError>(())
            });
            turn.map_err(|err| (first, err.into()))??;
            if stale.is_empty() {
                return Ok(());
            }
        }
        let busy = stale.first().map_or(first, |place| targets[*place].first());
        Err((busy, CmdError::user("The text kept changing")))
    }

    /// Once the disk operation begins, cancellation must wait for buffers to catch up.
    async fn run(&self, kind: &Kind) -> CmdResult {
        self.stops.check()?;
        let vfs = &self.core.services().vfs;
        let may_begin = || -> CmdResult {
            self.core.update(|cx| {
                self.stops.check()?;
                if let Some(action) = &self.action {
                    action.check(cx.editor())?;
                }
                free(cx.editor(), kind)
            })?
        };
        match kind {
            Kind::Directory { path } => {
                may_begin()?;
                vfs.create_direct(path, FileKind::Dir)
                    .await
                    .map_err(|err| failed("create", path, &err))
            }
            Kind::Create { path, .. } => {
                may_begin()?;
                let created = vfs.create_direct(path, FileKind::File).await;
                created.map_err(|err| failed("create", path, &err))?;
                self.take_in(path).await
            }
            Kind::Rename { from, to, known } => {
                let (_turns, open) = self.hold(kind).await?;
                may_begin()?;
                let renamed = vfs.rename_known(&from.path, &to.path, known).await;
                renamed.map_err(|err| failed("rename", &from.path, &err))?;
                Ok(self
                    .core
                    .update(|cx| follow(cx, open, &to.path, self.action.as_deref()))?)
            }
            Kind::Delete { name, known } => {
                let _turns = self.hold(kind).await?;
                let checked = self
                    .stops
                    .until(self.checks.deletion(&self.core, &name.path, known))
                    .await??;
                may_begin()?;
                let removed = vfs.remove_known(&name.path, &checked).await;
                removed.map_err(|err| failed("delete", &name.path, &err))
            }
        }
    }

    /// Hold write turns until buffers follow the operation so a concurrent save cannot
    /// recreate a moved or deleted file.
    async fn hold(&self, kind: &Kind) -> Result<(Vec<WriteTurn>, Vec<OpenFile>), CmdError> {
        loop {
            let open = self.open_in(kind).await?;
            let source = kind
                .takes_away()
                .map(|(name, stat)| (name.path.as_path(), Some(stat)));
            let destination = match kind {
                Kind::Rename { to, .. } => Some((to.path.as_path(), None)),
                _ => None,
            };
            let visitors = open
                .iter()
                .map(|file| (file.binding.path.as_path(), file.binding.stat.as_ref()));
            let files = source.into_iter().chain(destination).chain(visitors);
            let turns = write_turns(&self.core, files, &self.alive);
            let turns = self.stops.until(turns).await??;
            // Another file may have been opened there while this waited for the turns.
            if self.open_in(kind).await? == open {
                return Ok((turns, open));
            }
        }
    }

    async fn open_in(&self, kind: &Kind) -> Result<Vec<OpenFile>, CmdError> {
        self.learn(std::iter::once(kind)).await?;
        let moved = kind.takes_away().map(|(name, _)| name);
        Ok(self.core.read(|r| {
            let spellings = self.spellings.borrow();
            moved.map_or_else(Vec::new, |name| spellings.open_in(r.editor(), name))
        })?)
    }

    async fn learn<'a>(&self, kinds: impl Iterator<Item = &'a Kind>) -> CmdResult {
        learn(&self.core, &self.spellings, kinds).await
    }

    /// Never revert over text or file settings changed while the file was being created.
    async fn take_in(&self, path: &Path) -> CmdResult {
        let empty = self.core.update(|cx| {
            let ed = cx.editor();
            let buffer = ed.buffers.visiting(path)?;
            can_take_in(ed, buffer).then_some(buffer)
        })?;
        if let Some(buffer) = empty {
            let opts = RevertOpts {
                noconfirm: true,
                preserve_modes: true,
            };
            // The file is there either way, and an edit of its text checks what the buffer holds.
            let _ = revert(&self.core, buffer, opts, &CancelToken::detached()).await;
        }
        Ok(())
    }
}

fn can_take_in(ed: &mut Editor, buffer: BufferId) -> bool {
    ed.flush(buffer);
    ed.buffers
        .get(buffer)
        .is_none_or(|b| b.text().is_empty() && !b.unsaved_file())
}

/// Only the file system can tell whether names differing in case refer to the same entry.
#[derive(Default)]
pub(super) struct Spellings(FxHashMap<(PathBuf, PathBuf), bool>);

#[derive(PartialEq)]
struct OpenFile {
    buffer: BufferId,
    binding: FileBinding,
    rest: PathBuf,
}

fn split_at<'a>(path: &'a Path, dir: &Path) -> Option<(&'a Path, &'a Path)> {
    let mut parts = path.components();
    for part in dir.components() {
        let (part, other) = (part.as_os_str(), parts.next()?.as_os_str());
        let same = part.eq_ignore_ascii_case(other)
            || !(part.is_ascii() && other.is_ascii()) && folded(part) == folded(other);
        if !same {
            return None;
        }
    }
    let rest = parts.as_path();
    let start = path.ancestors().nth(rest.components().count())?;
    Some((start, rest))
}

impl Spellings {
    fn starts<'a>(
        file: &'a FileBinding,
        name: &'a Name,
    ) -> impl Iterator<Item = (&'a Path, &'a Path, &'a Path)> {
        let paths = std::iter::once(&file.path).chain(&file.canonical);
        paths.flat_map(move |path| {
            [&name.path, &name.real]
                .into_iter()
                .filter_map(move |dir| split_at(path, dir).map(|(start, rest)| (start, &**dir, rest)))
        })
    }

    fn open_in(&self, ed: &Editor, name: &Name) -> Vec<OpenFile> {
        let leads = |start: &Path, dir: &Path| {
            start == dir || self.0.get(&(start.to_path_buf(), dir.to_path_buf())) == Some(&true)
        };
        let files = ed
            .buffers
            .iter()
            .filter_map(|(id, b)| Some((id, b.file.as_ref()?)));
        files
            .filter_map(|(buffer, file)| {
                let mut starts = Self::starts(file, name);
                let (_, _, rest) = starts.find(|(start, dir, _)| leads(start, dir))?;
                Some(OpenFile {
                    buffer,
                    binding: file.clone(),
                    rest: rest.to_path_buf(),
                })
            })
            .collect()
    }

    fn unknown(&self, ed: &Editor, name: &Name) -> Vec<(PathBuf, PathBuf)> {
        let files = ed.buffers.iter().filter_map(|(_, b)| b.file.as_ref());
        files
            .flat_map(|file| Self::starts(file, name))
            .filter(|(start, dir, _)| start != dir)
            .map(|(start, dir, _)| (start.to_path_buf(), dir.to_path_buf()))
            .filter(|pair| !self.0.contains_key(pair))
            .collect()
    }
}

/// Repeat the check because more files can open while the file system answers.
pub(super) async fn learn<'a>(
    core: &AsyncCx,
    spellings: &RefCell<Spellings>,
    kinds: impl Iterator<Item = &'a Kind>,
) -> CmdResult {
    let taken: Vec<&Name> = kinds.filter_map(|kind| Some(kind.takes_away()?.0)).collect();
    loop {
        let unknown = core.read(|r| {
            let spellings = spellings.borrow();
            let names = taken.iter();
            names
                .flat_map(|name| spellings.unknown(r.editor(), name))
                .collect::<FxHashSet<_>>()
        })?;
        if unknown.is_empty() {
            return Ok(());
        }
        for pair in unknown {
            let same = same_entry(&*core.services().vfs, &pair.0, &pair.1).await;
            let same = same.map_err(|err| failed("check", &pair.0, &err))?;
            spellings.borrow_mut().0.insert(pair, same);
        }
    }
}

async fn same_entry(vfs: &dyn Vfs, a: &Path, b: &Path) -> io::Result<bool> {
    let (Some(at_a), Some(at_b)) = try_join(async { if_present(vfs.lstat(a).await) }, async {
        if_present(vfs.lstat(b).await)
    })
    .await?
    else {
        return Ok(false);
    };
    // Hard links can have the same id and differ only in case. Verify the
    // stored names, propagating lookup errors before changing any buffers.
    if let (Some(a), Some(b)) = (at_a.id, at_b.id)
        && (a != b || at_a.kind == FileKind::Dir || (at_a.nlink == 1 && at_b.nlink == 1))
    {
        return Ok(a == b);
    }
    let (a, b) = try_join(vfs.canonicalize(a), vfs.canonicalize(b)).await?;
    Ok(a == b)
}

pub(super) fn allowed(
    ed: &mut Editor,
    operations: &[Operation],
    spellings: &Spellings,
) -> Result<(), StepError> {
    for Operation { step, kind } in operations {
        let allowed = saved_below(ed, kind, spellings).and_then(|()| free(ed, kind));
        allowed.map_err(|err| (*step, err))?;
    }
    Ok(())
}

/// An untouched empty buffer can take in a newly created file.
fn free(ed: &mut Editor, kind: &Kind) -> CmdResult {
    let taken = |path: &Path| Err(CmdError::user(format!("{} is open", path.display())));
    match kind {
        Kind::Create { path, .. } => match ed.buffers.visiting(path) {
            Some(buffer) if !can_take_in(ed, buffer) => taken(path),
            _ => Ok(()),
        },
        Kind::Rename { to, .. } if !Spellings::default().open_in(ed, to).is_empty() => taken(&to.path),
        Kind::Rename { .. } | Kind::Delete { .. } | Kind::Directory { .. } => Ok(()),
    }
}

/// Check before applying this edit's own changes, which move with the directory.
fn saved_below(ed: &mut Editor, kind: &Kind, spellings: &Spellings) -> CmdResult {
    let Kind::Rename { from, known, .. } = kind else {
        return Ok(());
    };
    if known.kind != FileKind::Dir {
        return Ok(());
    }
    for OpenFile { buffer, binding, .. } in spellings.open_in(ed, from) {
        ed.flush(buffer);
        if ed.buffers.get(buffer).is_some_and(|b| b.modified()) {
            let path = binding.path.display();
            return Err(CmdError::user(format!("{path} has unsaved changes")));
        }
    }
    Ok(())
}

/// A buffer may have switched files while the rename was in progress.
/// `file.renamed` reopens documents under their new names.
fn follow(cx: &mut Cx<'_>, open: Vec<OpenFile>, to: &Path, action: Option<&ActionDocument>) {
    for OpenFile {
        buffer,
        binding,
        rest,
    } in open
    {
        if bound(cx.editor(), buffer, &binding) {
            let path = below(to, &rest);
            if let Some(action) = action {
                action.moving(cx.editor(), buffer, &path);
            }
            visit::renamed(cx, buffer, path);
        }
    }
}

/// Commit all text edits now so a later file operation failure cannot roll them back.
fn apply(cx: &mut Cx<'_>, targets: &mut [Target]) -> Result<(), StepError> {
    let mut done = Vec::new();
    for target in targets {
        let Some(prepared) = target.prepared.take() else {
            continue;
        };
        let applied = cx
            .edit_with(target.buffer, Origin::User, Caps::empty())
            .is_ok_and(|mut tx| tx.apply_prepared(prepared).is_ok());
        if !applied {
            debug_assert!(false, "a checked change was refused");
            for buffer in done {
                cx.rollback(buffer);
            }
            return Err((target.first(), target_changed(&target.binding.path)));
        }
        done.push(target.buffer);
    }
    for buffer in done {
        commit_buffer(cx, buffer);
    }
    Ok(())
}

pub(super) fn failed(what: &str, path: &Path, err: &io::Error) -> CmdError {
    CmdError::user(format!("Cannot {what} {}: {err}", path.display()))
}

fn step_failure(steps: &[Planned], progress: &[Progress], step: usize, err: &CmdError) -> CmdError {
    let list = |wanted: Progress| {
        let names: Vec<String> = steps
            .iter()
            .zip(progress)
            .enumerate()
            .filter(|(i, (_, progress))| *i != step && **progress == wanted)
            .map(|(_, (planned, _))| planned.step.describe())
            .collect();
        if names.is_empty() {
            "none".to_owned()
        } else {
            names.join(", ")
        }
    };
    CmdError::user(format!(
        "{}: {err}. Completed: {}. Still pending: {}",
        steps[step].step.describe(),
        list(Progress::Done),
        list(Progress::Pending)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rename(language: &str, text: &str, at: usize, new: &str) -> Rename {
        let pack = ned_lang::pack::builtin()
            .iter()
            .find(|p| p.name() == language)
            .unwrap();
        let pack = ned_lang::Pack::parse(ned_base::LanguageId(0), &pack.files()).unwrap();
        Rename {
            started: std::time::SystemTime::now(),
            buffer: BufferId::default(),
            text: Text::from(text),
            at,
            language: Some(Arc::new(pack.def)),
            new: Arc::from(new),
        }
    }

    fn step(text: &Text, range: Range<usize>, new: &str, version: Option<i32>) -> Step {
        Step::Edit {
            path: PathBuf::new(),
            version,
            edits: Arc::new(vec![ned_lsp::lsp_types::TextEdit {
                range: PositionEncoding::Utf16.range(text, range),
                new_text: new.to_owned(),
            }]),
        }
    }

    fn verifies(
        rename: &Rename,
        origin: Range<usize>,
        current: &str,
        at: Range<usize>,
        replacement: &str,
    ) -> bool {
        let encoding = PositionEncoding::Utf16;
        let source = step(&rename.text, origin, &rename.new, None);
        let spelling = rename.spelling(encoding, Some(&source));
        let text = Text::from(current);
        let edit = Planned {
            step: step(&text, at, replacement, None),
            skipped: false,
        };
        compose(
            &text,
            encoding,
            &[edit],
            &[0],
            Some(Check::Disk(&spelling)),
            rename.language.as_deref(),
        )
        .is_ok()
    }

    #[test]
    fn only_an_unversioned_bare_rename_of_unrelated_text_is_stray() {
        for (old, before, replacement, version, stray) in [
            ("alpha", "other", "beta", None, true),
            ("n_items", "entries", "beta", None, true),
            ("alpha", "other", "beta", Some(7), false),
            ("field", "field", "beta", None, false),
            ("field", "Foo { field }", "beta", None, false),
            ("obj.field", "field", "beta", None, false),
            ("MyName", "MY_NAME", "beta", None, false),
            ("my-name", "myName", "beta", None, false),
            ("foo", "", "beta", None, false),
            ("foo", "bar", "foo: beta", None, false),
            ("foo", "import {foo as b}", "import {beta as b}", None, false),
        ] {
            let name = Spelling {
                old: Cow::Borrowed(old),
                new: "beta",
                separate_dollar: false,
            };
            let text = Text::from(before);
            let edit = Planned {
                step: step(&text, 0..text.len(), replacement, version),
                skipped: false,
            };
            let result = compose(
                &text,
                PositionEncoding::Utf16,
                &[edit],
                &[0],
                Some(Check::Document(&name)),
                None,
            );
            assert_eq!(result.is_err(), stray, "{old} at {before} -> {replacement}");
        }
    }

    #[test]
    fn a_wide_origin_edit_does_not_define_the_name() {
        let qualified = rename("typescript", "x.Other", 0, "y");
        assert!(!verifies(&qualified, 0..7, "x.Other", 0..7, "y"));
        assert!(verifies(&qualified, 0..7, "x.Other", 0..7, "y.Other"));
        let shorthand = rename("typescript", "({x: y})", 2, "y");
        assert!(verifies(&shorthand, 2..6, "x", 0..1, "y"));
    }

    #[test]
    fn an_expansion_needs_the_corresponding_list_on_disk() {
        let name = rename("typescript", "value", 1, "total");
        for (text, replacement, valid) in [
            ("[value]", "value: total", false),
            ("foo(x, value, y)", "value: total", false),
            ("if (x) {value}", "value: total", false),
            ("'({value})'", "value: total", false),
            ("({value})", "total + unrelated", false),
            ("({value})", "total as value", false),
            ("import {value} from 'm'", "value: total", false),
            ("export { x, value }", "total as value", true),
            ("({x, /* key */ value, y})", "value: total", true),
            ("[value]", "total", true),
        ] {
            let start = text.find("value").unwrap();
            assert_eq!(
                verifies(&name, 0..5, text, start..start + 5, replacement),
                valid,
                "{text}"
            );
        }
    }

    #[test]
    fn a_rename_can_select_one_name_in_a_qualified_symbol() {
        let java = rename("java", "@interface Marker {}", 12, "Flag");
        assert!(verifies(&java, 11..17, "@Marker", 1..7, "Flag"));
        for language in ["java", "kotlin", "c-sharp", "dart", "swift"] {
            let annotation = rename(language, "@Marker", 0, "Flag");
            assert!(verifies(&annotation, 1..7, "Marker", 0..6, "Flag"), "{language}");
        }
        let clj = rename("clojure", "lib/foo", 5, "bar");
        assert!(verifies(&clj, 4..7, "other/foo", 6..9, "bar"));
        assert!(!verifies(&clj, 4..7, "other/foo-bar", 6..9, "bar"));
        assert!(!verifies(&clj, 4..7, "foo'", 0..3, "bar"));
        for language in ["vue", "svelte"] {
            let field = rename(language, "store.count", 8, "total");
            assert!(verifies(&field, 6..11, "bind:count", 5..10, "total"));
            assert!(verifies(&field, 6..11, "store.count", 6..11, "total"));
        }
        let dotted = rename("r", "data.frame", 7, "table");
        assert!(verifies(&dotted, 0..10, "data.frame", 0..10, "table"));
        for language in ["css", "scss"] {
            let selector = rename(language, ".header", 2, "title");
            assert!(verifies(&selector, 1..7, ".card.header", 6..12, "title"));
        }
        let js = rename("javascript", "$value", 2, "total");
        assert!(!verifies(&js, 1..6, "value", 0..5, "total"));
    }

    #[test]
    fn a_rename_cannot_split_punctuation_inside_an_identifier() {
        for (language, name, longer) in [
            ("r", "data", "data.frame"),
            ("clojure", "foo", "foo?"),
            ("clojure", "foo", "foo!"),
        ] {
            let short = rename(language, name, 1, "records");
            let full = rename(language, longer, 1, "records");
            let part = 0..name.len();
            assert!(!verifies(&short, part.clone(), longer, part.clone(), "records"));
            assert!(!verifies(&full, part.clone(), name, part, "records"));
        }
    }

    #[test]
    fn a_wide_rename_may_preserve_an_unrelated_occurrence() {
        let text = "(foo other/foo)";
        for (new, replacement, valid) in [
            ("bar", "(bar other/foo)", true),
            ("bar", "(foo other/bar)", true),
            ("bar", "(bar other/bar)", true),
            ("fo", "(foo other/fo)", true),
            ("food", "(foo other/food)", true),
            ("bar", text, false),
            ("bar", "(bar another/foo)", false),
            ("bar", "(bar other/baz)", false),
        ] {
            let name = rename("clojure", "foo", 1, new);
            assert_eq!(
                verifies(&name, 0..3, text, 0..text.len(), replacement),
                valid,
                "{replacement}"
            );
        }
    }

    #[test]
    fn symbol_boundaries_include_hyphens_and_respect_a_separate_sigil() {
        let clj = rename("clojure", "foo-bar", 3, "baz");
        assert!(verifies(&clj, 0..7, "(foo-bar)", 1..8, "baz"));
        assert!(!verifies(&clj, 0..7, "foo-bar-baz", 0..7, "baz"));
        let php = rename("php", "$value", 2, "total");
        assert!(verifies(&php, 1..6, "$value", 1..6, "total"));
        assert!(!verifies(&php, 1..6, "$values", 1..6, "total"));
        let js = rename("javascript", "value", 2, "total");
        assert!(!verifies(&js, 0..5, "$value", 1..6, "total"));
    }

    #[test]
    fn a_path_is_split_where_it_differs_only_in_case() {
        let split = |path: &'static str, dir: &str| {
            split_at(Path::new(path), Path::new(dir))
                .map(|(start, rest)| (start.to_str().unwrap(), rest.to_str().unwrap()))
        };
        assert_eq!(split("/w/Foo/a.rs", "/w/foo"), Some(("/w/Foo", "a.rs")));
        assert_eq!(split("/w/É/a/b.rs", "/w/é"), Some(("/w/É", "a/b.rs")));
        assert_eq!(split("/w/foo", "/w/foo"), Some(("/w/foo", "")));
        assert_eq!(split("/w/foobar/a.rs", "/w/foo"), None);
        assert_eq!(split("/w", "/w/foo"), None);
    }
}
