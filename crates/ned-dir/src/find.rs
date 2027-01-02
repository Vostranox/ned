// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Search marked files locally or with `rg` on their host.
//! Query replacement must search unsaved text because that is what it will replace.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BatchSink, CancelToken, ColumnUnit, Prio};
use ned_complete::export::{Export, begin_category_search};
use ned_complete::source::{Candidate, Category};
use ned_core::command::dispatch::run_nested;
use ned_core::command::{ArgSpec, ArgValue, Args, CmdResult, Initial, Invocation, StaticPlace};
use ned_core::list::{FileRef, LocPos, Target};
use ned_core::prompt::{Asker, ask};
use ned_core::redisplay::modeline::WorkNotice;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError};
use ned_search::grep::{GrepBatch, GrepHit, GrepOptions, grep_with_unsaved, matches_text};
use ned_search::regex::{CaseMode, Context, Pattern};
use ned_text::Text;

use crate::buffer;
use crate::listing::Entry;
use crate::marks;
use crate::regexp::{grep_query, read_pattern};

const MAX_HITS: usize = 100_000;

const OMITTED: &str = "[Omitted long line]";

type Unsaved = Vec<(PathBuf, Text)>;

const REPLACE_PROMPT: &str = "Query replace regexp in files: ";

const QUERY_REPLACE: &str = "replace.query_regexp";

const PROMPT: &str = "Search marked files (regexp): ";

#[derive(Default, Clone)]
struct Found {
    files: std::collections::BTreeMap<Arc<Path>, Vec<GrepHit>>,
    hits: usize,
    cut: bool,
}

impl Found {
    /// Buffer line ranges appended by this batch, after grouping its hits by path.
    fn add_rows(&mut self, batch: GrepBatch) -> Vec<std::ops::RangeInclusive<u32>> {
        let starts: rustc_hash::FxHashMap<_, _> = batch
            .hits
            .iter()
            .take(MAX_HITS - self.hits)
            .map(|hit| {
                (
                    Arc::clone(&hit.path),
                    self.files.get(&hit.path).map_or(0, Vec::len),
                )
            })
            .collect();
        self.add(batch);
        let mut first = 1;
        self.files
            .iter()
            .filter_map(|(path, hits)| {
                let next = first + hits.len() as u32;
                let range = starts.get(path).map(|&start| first + start as u32..=next - 1);
                first = next;
                range
            })
            .collect()
    }

    fn add(&mut self, batch: GrepBatch) {
        let room = MAX_HITS - self.hits;
        let mut hits = batch.hits;
        if hits.len() > room {
            hits.truncate(room);
            self.cut = true;
        }
        self.hits += hits.len();
        for hit in hits {
            self.files.entry(Arc::clone(&hit.path)).or_default().push(hit);
        }
    }

    /// A capped list is complete. Stop only the worker, leaving the list's generation active.
    fn finish_if_full(&self, producer: &CancelToken) -> bool {
        if self.cut {
            producer.cancel();
        }
        self.cut
    }

    /// Hits arrive in line order within each file, so only the files need sorting.
    fn candidates(&self, root: &Path) -> Vec<Candidate> {
        self.files
            .values()
            .flatten()
            .map(|hit| candidate(hit, root))
            .collect()
    }
}

fn candidate(hit: &GrepHit, root: &Path) -> Candidate {
    let shown = hit.path.strip_prefix(root).unwrap_or(&hit.path);
    let text = if hit.omitted {
        OMITTED.into()
    } else {
        String::from_utf8_lossy(&hit.line)
    };
    let line = u32::try_from(hit.line_number).unwrap_or(u32::MAX);
    Candidate::new(format!("{}:{line}:{text}", ned_platform::path::shown(shown))).with_target(
        Target::Location {
            file: FileRef::Path(hit.path.to_path_buf()),
            at: LocPos::LineCol {
                line,
                col: 0,
                unit: ColumnUnit::Char,
            },
            end: None,
        },
    )
}

fn result_reading(
    cx: &mut ned_core::Cx<'_>,
    buf: ned_base::BufferId,
    generation: ned_base::Generation,
) -> ned_core::list::provider::Reading {
    ned_core::list::provider::Reading::start(cx, buf, generation, "grep", move |cx| {
        let ed = cx.editor();
        ed.flush(buf);
        let Some(b) = ed.buffers.get(buf) else {
            return;
        };
        let end = b.text().line_range(0).end;
        let heading = b.text().slice(0..end).to_string();
        let heading = heading
            .trim_end_matches("   Searching…")
            .trim_end_matches(" so far…");
        let _ = cx
            .edit_with(
                buf,
                ned_core::edit::Origin::Provider,
                ned_core::edit::Caps::WRITABLE | ned_core::edit::Caps::NO_UNDO,
            )
            .and_then(|mut tx| tx.replace(0..end, &format!("{heading}   Stopped")));
    })
    .stopped_by_interrupt(cx)
}

async fn search_files(
    core: &AsyncCx,
    cancel: &CancelToken,
    roots: Vec<PathBuf>,
    pattern: &ned_search::regex::Pattern,
    options: &GrepOptions,
    unsaved: Unsaved,
    sink: BatchSink<GrepBatch>,
) -> Result<Vec<String>, CmdError> {
    use ned_search::walk::WalkError;
    let (hosts, local): (Vec<_>, Vec<_>) = roots
        .into_iter()
        .partition(|p| ned_platform::fs::ssh::is_remote(p));
    let query = grep_query(pattern, options)?;
    let host_sink = sink.clone();
    let scan = async move {
        if local.is_empty() {
            return Ok(None);
        }
        let opts = options.clone();
        let searched = core
            .services()
            .cpu
            .run(Prio::Io, cancel.clone(), move |tok| {
                let roots: Vec<_> = local.iter().map(PathBuf::as_path).collect();
                grep_with_unsaved(&roots, &query, &opts, &unsaved, None, tok, &|hits| {
                    let _ = sink.push_blocking(hits);
                })
            })
            .await?;
        match searched {
            Ok(()) => Ok(None),
            Err(WalkError::Incomplete { count, first }) => Ok(Some(format!("{count} skipped ({first})"))),
            Err(WalkError::Cancelled) => Err(CmdError::Cancelled),
            Err(err) => Err(CmdError::user(err.to_string())),
        }
    };
    let (skipped, mut failures) = tokio::try_join!(
        scan,
        search_hosts(core, cancel, hosts, pattern, options, host_sink)
    )?;
    failures.extend(skipped);
    Ok(failures)
}

pub(crate) fn incomplete(failures: &[String]) -> String {
    format!("Search incomplete: {}", failures.join(", "))
}

pub(crate) fn report_failures(core: &AsyncCx, failures: &[String], fatal: bool) -> Result<(), CmdError> {
    if failures.is_empty() {
        return Ok(());
    }
    let message = incomplete(failures);
    if fatal {
        return Err(CmdError::user(message));
    }
    core.update(|cx| cx.editor().message(message))?;
    Ok(())
}

/// Split by directory so unrelated results can arrive while one host is slow.
fn host_directories(hosts: Vec<PathBuf>, failures: &mut Vec<String>) -> Vec<(PathBuf, Vec<OsString>)> {
    use ned_platform::fs::ssh::RemoteName;
    let mut directories = std::collections::BTreeMap::<PathBuf, Vec<OsString>>::new();
    for path in hosts {
        let name = match RemoteName::operand(&path) {
            Ok(name) => name,
            Err(err) => {
                failures.push(err.to_string());
                continue;
            }
        };
        let host_path = name.path();
        let (parent, file) = match host_path.file_name() {
            Some(file) => (host_path.parent().unwrap_or(host_path), file),
            None => (host_path, std::ffi::OsStr::new(".")),
        };
        let parent = if parent.as_os_str().is_empty() && !host_path.as_os_str().is_empty() {
            Path::new("~")
        } else {
            parent
        };
        directories
            .entry(name.with_path(parent).to_path())
            .or_default()
            .push(file.to_owned());
    }
    directories
        .iter()
        // Keep each batch small enough for the remote command line.
        .flat_map(|(base, names)| names.chunks(128).map(|names| (base.clone(), names.to_vec())))
        .collect()
}

fn host_filters(options: &GrepOptions) -> Vec<OsString> {
    let mut args = vec![OsString::from("--hidden")];
    if options.ignore == ned_search::walk::IgnoreMode::None {
        args.push("--no-ignore".into());
    }
    for glob in &options.globs {
        args.extend(["-g".into(), glob.into()]);
    }
    args
}

async fn search_hosts(
    core: &AsyncCx,
    cancel: &CancelToken,
    hosts: Vec<PathBuf>,
    pattern: &ned_search::regex::Pattern,
    options: &GrepOptions,
    sink: BatchSink<GrepBatch>,
) -> Result<Vec<String>, CmdError> {
    let case = match options.case {
        ned_search::regex::CaseMode::Fold => "-i",
        ned_search::regex::CaseMode::Exact => "-s",
        ned_search::regex::CaseMode::Smart => "--smart-case",
    };
    let mut args: Vec<OsString> = [
        "--line-buffered",
        "--null",
        "--line-number",
        "--with-filename",
        "--no-heading",
        "--engine=auto",
        case,
    ]
    .into_iter()
    .map(Into::into)
    .collect();
    args.extend(host_filters(options));
    if let Some(max) = options.max_count {
        args.push(format!("--max-count={max}").into());
    }
    let regexp = ned_search::regex::syntax::line_ends_before_cr(pattern.as_str());
    args.extend(["-e".into(), regexp.into(), "--".into()]);
    let mut failures = Vec::new();
    let directories = host_directories(hosts, &mut failures);
    let sink = &sink;
    let runs = crate::host_search::run_all(directories.iter().map(|(base, names)| {
        let mut selected = args.clone();
        selected.extend_from_slice(names);
        async move {
            crate::host_search::run(
                core,
                base,
                crate::host_search::Tool::Rg {
                    max_columns: options.max_columns,
                },
                selected,
                cancel,
                async |bytes| {
                    let batch = parse_host_hits(base, bytes, options.max_columns)?;
                    sink.push(batch).await.map_err(|_| CmdError::Cancelled)
                },
            )
            .await
        }
    }));
    failures.append(&mut runs.await?);
    Ok(failures)
}

/// Which files in `wanted` the host would search. A partial list cannot decide which buffers to skip.
async fn searched_on_hosts(
    core: &AsyncCx,
    cancel: &CancelToken,
    hosts: Vec<PathBuf>,
    options: &GrepOptions,
    wanted: &[PathBuf],
) -> Result<Vec<PathBuf>, CmdError> {
    let mut args = host_filters(options);
    args.extend(["--files", "--null", "--"].map(Into::into));
    let mut failures = Vec::new();
    let directories = host_directories(hosts, &mut failures);
    let found = std::cell::RefCell::new(Vec::new());
    let runs = crate::host_search::run_all(directories.iter().map(|(base, names)| {
        let mut selected = args.clone();
        selected.extend_from_slice(names);
        let found = &found;
        async move {
            let tool = crate::host_search::Tool::RgFiles;
            crate::host_search::run(core, base, tool, selected, cancel, async |bytes| {
                let paths = bytes.split(|b| *b == 0).filter(|p| !p.is_empty());
                let paths = paths.map(|p| base.join(ned_platform::remote::names::host_path_of_bytes(p)));
                found.borrow_mut().extend(paths.filter(|p| wanted.contains(p)));
                Ok(())
            })
            .await
        }
    }));
    failures.append(&mut runs.await?);
    report_failures(core, &failures, true)?;
    Ok(found.into_inner())
}

/// For unsaved files below a remote root, let the host decide which paths its ignore rules admit.
async fn decide_unsaved_on_hosts(
    core: &AsyncCx,
    cancel: &CancelToken,
    roots: Vec<PathBuf>,
    pattern: &Pattern,
    options: &GrepOptions,
    unsaved: Unsaved,
    paths: &mut std::collections::BTreeSet<PathBuf>,
) -> Result<(), CmdError> {
    let names = crate::host_search::visiting(core, &roots, unsaved).await?;
    let (chosen, below): (Vec<_>, Vec<_>) = names.into_iter().partition(|(path, _)| roots.contains(path));
    let mut searched = chosen;
    if !below.is_empty() {
        let wanted: Vec<PathBuf> = below.iter().map(|(path, _)| path.clone()).collect();
        let dirs = roots
            .into_iter()
            .filter(|root| wanted.iter().any(|path| path.starts_with(root)))
            .collect();
        let seen = searched_on_hosts(core, cancel, dirs, options, &wanted).await?;
        searched.extend(below.into_iter().filter(|(path, _)| seen.contains(path)));
    }
    let query = grep_query(pattern, options)?;
    let decided = core
        .services()
        .cpu
        .run(Prio::Io, cancel.clone(), move |tok| {
            searched
                .into_iter()
                .map(|(path, text)| Ok((path, matches_text(&query, &text, tok)?)))
                .collect::<Result<Vec<_>, ned_search::walk::WalkError>>()
        })
        .await?
        .map_err(|err| CmdError::user(err.to_string()))?;
    for (path, matches) in decided {
        if matches {
            paths.insert(path);
        } else {
            paths.remove(&path);
        }
    }
    Ok(())
}

/// File discovery needs only the first hit per file and none of the matching text.
pub(crate) fn file_search_options(options: &GrepOptions) -> GrepOptions {
    GrepOptions {
        max_count: Some(1),
        max_columns: Some(0),
        ..options.clone()
    }
}

/// Unlike the results list, file discovery for replacement has no `MAX_HITS` limit.
pub(crate) async fn matching_files(
    core: &AsyncCx,
    inv: &Invocation,
    roots: Vec<PathBuf>,
    pattern: &ned_search::regex::Pattern,
    options: &GrepOptions,
    unsaved: Unsaved,
) -> Result<(std::collections::BTreeSet<PathBuf>, Vec<String>), CmdError> {
    let options = file_search_options(options);
    let (on_hosts, local): (Unsaved, Unsaved) = unsaved
        .into_iter()
        .partition(|(path, _)| ned_platform::fs::ssh::is_remote(path));
    let all = roots.clone();
    let (sink, mut batches) = ned_base::batch_reader(ned_base::BatchLimits::ITEMS);
    let collect = async move {
        let mut paths = std::collections::BTreeSet::new();
        while let Some(GrepBatch { hits }) = batches.recv().await {
            paths.extend(hits.into_iter().map(|h| h.path.to_path_buf()));
        }
        Ok(paths)
    };
    let search = async {
        let (failures, mut paths) = tokio::try_join!(
            search_files(core, &inv.cancel, roots, pattern, &options, local, sink),
            collect
        )?;
        // An unsaved edit can invalidate a disk hit as well as add a new one.
        if !on_hosts.is_empty() {
            decide_unsaved_on_hosts(core, &inv.cancel, all, pattern, &options, on_hosts, &mut paths).await?;
        }
        Ok::<_, CmdError>((failures, paths))
    };
    let (failures, paths) = core.interruptible(inv, search).await??;
    if paths.is_empty() {
        report_failures(core, &failures, true)?;
    }
    Ok((paths, failures))
}

/// Parse whole `rg` records (`path NUL line:text LF`).
fn parse_host_hits(base: &Path, mut bytes: &[u8], max: Option<usize>) -> Result<GrepBatch, CmdError> {
    let mut hits = Vec::new();
    let malformed = || CmdError::user("Invalid rg result from host");
    while !bytes.is_empty() {
        let nul = bytes.iter().position(|b| *b == 0).ok_or_else(malformed)?;
        let path = ned_platform::remote::names::host_path_of_bytes(&bytes[..nul]);
        bytes = &bytes[nul + 1..];
        let eol = bytes.iter().position(|b| *b == b'\n').unwrap_or(bytes.len());
        let row = &bytes[..eol];
        let colon = row.iter().position(|b| *b == b':').ok_or_else(malformed)?;
        let line_number = std::str::from_utf8(&row[..colon])
            .ok()
            .and_then(|n| n.parse().ok())
            .ok_or_else(malformed)?;
        let text = row[colon + 1..].strip_suffix(b"\r").unwrap_or(&row[colon + 1..]);
        let omitted = max.is_some_and(|limit| text.len() > limit);
        hits.push(GrepHit {
            path: Arc::from(base.join(path)),
            line_number,
            line: if omitted { Vec::new() } else { text.to_vec() },
            omitted,
            omitted_match: None,
        });
        bytes = &bytes[(eol + 1).min(bytes.len())..];
    }
    Ok(GrepBatch { hits })
}

/// Section keys preserve point when a later batch inserts a file above it.
async fn render_results(
    core: &AsyncCx,
    result: ned_base::BufferId,
    generation: ned_base::Generation,
    root: &Path,
    regexp: &str,
    mut batches: ned_base::BatchReader<GrepBatch>,
    producer: &CancelToken,
) -> Result<Arc<Found>, CmdError> {
    let mut found = Arc::new(Found::default());
    loop {
        let batch = batches.recv().await;
        let first = found.hits == 0;
        let finished = batch.is_none();
        let added = if let Some(batch) = batch {
            let was_cut = found.cut;
            let added = Arc::make_mut(&mut found).add_rows(batch);
            if added.is_empty() && was_cut == found.cut {
                continue;
            }
            added
        } else {
            Vec::new()
        };
        let finished = finished || found.finish_if_full(producer);
        let (rows, root, regexp) = (found.clone(), root.to_owned(), regexp.to_owned());
        ned_core::section::render_doc(core, result, Some(generation), move |_| {
            use ned_core::list::header::{Count, Noun, Place, search_header};
            use ned_core::section::{SectionDoc, SectionSpec};
            let mut heading = search_header(
                "grep",
                &regexp,
                Place::Dir(&root),
                Some(Count::new(rows.hits, Noun::MATCH)),
            );
            if !finished {
                heading.push_str(" so far…");
            }
            if rows.cut {
                heading.push_str(" (limit reached)");
            }
            SectionDoc::build(|w| {
                w.line(&heading, None);
                for hit in rows.files.values().flatten() {
                    let c = candidate(hit, &root);
                    let key = format!("{:?}:{}", hit.path, hit.line_number);
                    let mut spec = SectionSpec::new("match", &key);
                    if let Some(target) = c.target {
                        spec = spec.item(
                            ned_core::list::Item::new(ned_core::list::ItemKind::Match).with_target(target),
                        );
                    }
                    w.section_with(spec, |w| {
                        w.line(&c.text, None);
                    });
                }
            })
        })
        .await?;
        if !added.is_empty() {
            core.update(|cx| {
                let ed = cx.editor();
                ed.flush(result);
                let Some(b) = ed.buffers.get_mut(result) else {
                    return;
                };
                for lines in added {
                    let start = b.text().line_range(*lines.start()).start;
                    let end = b.text().line_range(*lines.end()).end;
                    ned_core::list::align::widen_rows(b, start..end);
                }
                if first {
                    let at = b.text().line_range(1).start;
                    for (_, view) in &mut ed.views {
                        if view.buffer == result && view.sels.primary().head == 0 {
                            view.sels = ned_text::SelectionSet::new(at);
                        }
                    }
                }
            })?;
        }
        if finished {
            break;
        }
    }
    Ok(found)
}

/// Smart case is decided in the typed syntax, before translation to grep's syntax.
fn grep_options(pattern: &Pattern) -> GrepOptions {
    GrepOptions {
        case: if pattern.case_insensitive() {
            CaseMode::Fold
        } else {
            CaseMode::Exact
        },
        ..GrepOptions::default()
    }
}

fn case_rule(ed: &ned_core::Editor, inv: &Invocation) -> CaseMode {
    match ed
        .reg
        .options
        .id("search.case_fold")
        .map(|id| ned_core::option::store::value(ed, id, Some(inv.buffer), Some(inv.view)))
    {
        Some(ned_core::value::Value::Bool(false)) => CaseMode::Exact,
        _ => CaseMode::Smart,
    }
}

fn find_regexp(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (buf, files) = core.update(|cx| marks::chosen(cx, &inv))??;
        let root = core.read(|r| buffer::state(r.editor(), buf).map(|d| d.root.clone()))?;
        let root = root.ok_or_else(buffer::not_listing)?;
        let case = core.read(|r| case_rule(r.editor(), &inv))?;
        let (regexp, pattern) = read_pattern(&core, &inv, PROMPT, Context::Grep, case).await?;
        let options = grep_options(&pattern);
        let roots: Vec<PathBuf> = files.iter().map(|f| f.path.clone()).collect();
        let mut export = Export {
            prompt: Arc::from(PROMPT),
            source: Arc::from("grep"),
            input: Arc::clone(&regexp),
            dir: root.clone(),
            place: None,
            category: Category::Location,
            candidates: Vec::new(),
            recipe: None,
        };
        let (result, custom, _notice) = core.update(|cx| {
            let (result, custom) = begin_category_search(cx, &export)?;
            ned_core::view::display_buffer(
                cx,
                result,
                ned_core::view::DisplayAction::BottomPopup,
                ned_core::view::DisplayParams::POPUP,
            );
            let ed = cx.editor();
            let msg = ned_core::keymap::describe::substitute_keys(
                ed,
                result,
                "Searching marked files…  \\[keyboard.quit_dwim] to stop",
            )
            .into_owned();
            Ok::<_, CmdError>((result, custom, WorkNotice::say_literal(cx, msg)))
        })??;
        let runtime = core.clone();
        ned_core::list::provider::run(&runtime, result, |generation| async move {
            let token = core
                .read(|r| ned_core::list::provider::token(r.editor(), result, generation))?
                .ok_or(CmdError::Cancelled)?;
            let reading = core.update(|cx| result_reading(cx, result, generation))?;
            let (sink, batches) = ned_base::batch_reader(ned_base::BatchLimits::ITEMS);
            let producer = token.child();
            let search = async {
                match search_files(&core, &producer, roots, &pattern, &options, Vec::new(), sink).await {
                    Err(CmdError::Cancelled) if producer.is_cancelled() => Ok(None),
                    result => result.map(Some),
                }
            };
            let render = render_results(&core, result, generation, &root, &regexp, batches, &producer);
            let (failures, found) = tokio::try_join!(search, render)?;
            token.check()?;
            let failures = match failures {
                Some(failures) => failures,
                None if found.cut => Vec::new(),
                None => return Err(CmdError::Cancelled),
            };
            reading.finish();
            report_failures(&core, &failures, found.hits == 0)?;
            if found.cut {
                core.update(|cx| {
                    cx.editor()
                        .message(format!("Listed the first {MAX_HITS} matching lines"))
                })?;
            }
            if found.hits == 0 {
                return Err(CmdError::user(format!("No matches for: {regexp}")));
            }
            if let Some(custom) = custom {
                export.candidates = core
                    .services()
                    .cpu
                    .run(Prio::Interactive, inv.cancel.clone(), move |_| {
                        found.candidates(&root)
                    })
                    .await?;
                core.update(|cx| {
                    let buffer = custom.export(cx, export)?;
                    if let Some(view) = cx.editor().view_showing(result) {
                        cx.editor().show_buffer(view, buffer);
                    }
                    Ok::<_, CmdError>(())
                })??;
            }
            Ok(())
        })
        .await
    })
}

fn unsaved(ed: &ned_core::Editor) -> Unsaved {
    let mut unsaved = Vec::new();
    for (_, b) in ed.buffers.iter().filter(|(_, b)| b.modified()) {
        if let Some(file) = &b.file {
            unsaved.push((file.path.clone(), b.text().clone()));
            // The local walk resolves names itself. A host knows only the names it searched.
            if ned_platform::fs::ssh::is_remote(&file.path)
                && let Some(real) = &file.canonical
                && *real != file.path
            {
                unsaved.push((real.clone(), b.text().clone()));
            }
        }
    }
    unsaved
}

async fn check_marked(core: &AsyncCx, inv: &Invocation, files: &[Arc<Entry>]) -> CmdResult {
    core.interruptible(inv, Entry::check_all(&*core.services().vfs, files))
        .await?
        .map_err(|err| CmdError::user(ned_core::files::io_reason(&err)))
}

fn draft_stamps(ed: &ned_core::Editor) -> rustc_hash::FxHashMap<PathBuf, u64> {
    let mut stamps = rustc_hash::FxHashMap::default();
    for (_, b) in ed.buffers.iter().filter(|(_, b)| b.modified()) {
        if let Some(file) = &b.file {
            for path in std::iter::once(&file.path).chain(&file.canonical) {
                stamps.insert(path.clone(), b.text().stamp());
            }
        }
    }
    stamps
}

fn find_replace_regexp(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (_, files) = core.update(|cx| marks::chosen(cx, &inv))??;
        let case = core.read(|r| case_rule(r.editor(), &inv))?;
        let (regexp, pattern) = read_pattern(&core, &inv, REPLACE_PROMPT, Context::Grep, case).await?;
        let spec = ArgSpec::Text {
            prompt: Arc::from(format!("Query replace regexp in files {regexp} with: ")),
            history: Some(Arc::from("query-replace")),
            initial: Initial::Empty,
        };
        let ArgValue::Text(to) = ask(&core, Asker::of(&inv), &spec, None).await? else {
            return Err(CmdError::user("No replacement was read"));
        };
        // A marked file or directory may have been replaced during either prompt.
        check_marked(&core, &inv, &files).await?;
        let options = grep_options(&pattern);
        let roots = files.iter().map(|f| f.path.clone()).collect();
        let (unsaved, drafts) = core.read(|r| (unsaved(r.editor()), draft_stamps(r.editor())))?;
        let (matching, failures) = matching_files(&core, &inv, roots, &pattern, &options, unsaved).await?;
        report_failures(&core, &failures, false)?;
        if matching.is_empty() {
            return Err(CmdError::user(format!("No matches for: {regexp}")));
        }
        // A slow search can outlive the marked entry. Check it again before
        // the nested command takes its own snapshot of the files to edit.
        check_marked(&core, &inv, &files).await?;
        let now = core.read(|r| draft_stamps(r.editor()))?;
        if let Some(path) = matching.iter().find(|path| drafts.get(*path) != now.get(*path)) {
            return Err(CmdError::user(format!(
                "{}: buffer changed during the search",
                path.display()
            )));
        }
        // The nested command compiles the pair in the current view. Discovery may have
        // released the input gate, allowing a different buffer or options to take its place.
        if !core.read(|r| {
            let ed = r.editor();
            ed.views.get(inv.view).is_some_and(|v| v.buffer == inv.buffer)
                && case_rule(ed, &inv) == case
                && crate::regexp::typed_syntax(ed, inv.buffer, inv.view).0 == pattern.syntax()
        })? {
            return Err(CmdError::Cancelled);
        }
        let command = core
            .read(|r| r.editor().reg.commands.id(QUERY_REPLACE))?
            .ok_or_else(|| CmdError::user(format!("{QUERY_REPLACE} is not defined")))?;
        let mut args = Args::default();
        args.0.push(ArgValue::Text(regexp));
        args.0.push(ArgValue::Text(to));
        args.0.extend(matching.into_iter().map(ArgValue::Path));
        inv.cancel.check()?;
        run_nested(&core, &inv, command, inv.origin, Some(args)).await
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    buffer::define(
        reg,
        StaticPlace::Modes(&["dir"]),
        &[
            (
                "dir.find_regexp",
                "Search the saved contents of the marked entries or the entry at point for a regexp. \
                 Search directories recursively. List up to 100,000 matching lines.\n\n\
                 The listing's `regex.syntax` and `search.case_fold` apply throughout.",
                find_regexp,
            ),
            (
                "dir.find_replace_regexp",
                "Query-replace a regexp in the marked entries or the entry at point, file by file. \
                 Search directories recursively and include unsaved edits in open buffers.\n\n\
                 The listing's `regex.syntax` and `search.case_fold` apply throughout.",
                find_replace_regexp,
            ),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_hits_keep_the_host_and_the_exact_file_name() {
        let base = Path::new("/ssh:demo:/home/me");
        let hits = parse_host_hits(base, b"sub/a:b\x0042:found\nsub/b\x001:too long\n", Some(5))
            .expect("rg records")
            .hits;
        assert_eq!(hits[0].path.as_ref(), base.join("sub/a:b"));
        assert_eq!(
            (hits[0].line_number, hits[0].line.as_slice()),
            (42, b"found".as_slice())
        );
        assert!(hits[1].omitted);
        assert!(parse_host_hits(base, b"bad record", None).is_err());
    }
}
