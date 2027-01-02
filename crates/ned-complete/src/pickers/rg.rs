// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Grep picker. All query words must match the same line. Remote directories
//! and unsupported flags use external rg.

use std::borrow::Cow;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{ColumnUnit, CpuBudget};
use ned_core::command::{Args, CmdResult, Invocation, Prefix};
use ned_core::list::index::{FileRef, LocPos, Target};
use ned_core::list::line_targets::Searched;
use ned_core::option::store::effective;
use ned_core::option::{OptScope, OptValue, opt};
use ned_core::prompt::Asker;
use ned_core::prompt::history::HistoryView;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::CoreSender;
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_platform::fs::Stat;
use ned_search::grep::{GrepBatch, GrepHit, GrepOptions, GrepQuery};
use ned_search::regex::{CaseMode, RegexError, Syntax};
use ned_search::walk::WalkError;
use ned_text::Text;
use smallvec::SmallVec;

use super::{
    Where, buffer_dir, command, common_dir, external, fd, option_value, pick_in, project_root, region_seed,
    scope, search_label, searched_dirs, visit,
};
use crate::input;
use crate::session::{self, Choice, PickerContext, PickerDef, SearchPlace, SessionSpec, SortOrder};
use crate::source::inproc::{InProcSource, ProduceFn};
use crate::source::{Candidate, CandidateBatch, CandidateSink, Category, SourceRequest};

pub const NAME: &str = "grep";

pub(crate) const HISTORY: &str = "grep";

/// What rg prints for a line longer than `--max-columns`.
pub(super) const OMITTED: &str = "[Omitted long line]";

/// Handled in-process in addition to `session::IGNORE_OFF`.
pub(crate) const MAPPED: &[&str] = &[
    "-i",
    "--ignore-case",
    "-s",
    "--case-sensitive",
    "-S",
    "--smart-case",
    "-F",
    "--fixed-strings",
    // The picker already shows the file once per group, separate from the line text.
    "-I",
    "--no-filename",
    "-m",
    "--max-count",
    "-l",
    "--files-with-matches",
    "-g",
    "--glob",
    "-t",
    "--type",
    "-T",
    "--type-not",
    "-.",
    "--hidden",
];

pub(crate) const VALUED: &[(&str, &str)] = &[
    ("-m", "--max-count"),
    ("-g", "--glob"),
    ("-t", "--type"),
    ("-T", "--type-not"),
];

ned_core::declare_options! {
    /// Options the rg picker takes before the typed ones (`-s`, `-g !*.min.js`, `-t rust`).
    /// For `grep.project` and `grep.here`, as if typed first after ` -`: `-s` searches case-sensitively by
    /// default, `-g !*.min.js` leaves those files out, `-t rust` searches Rust files only (a typed `-S` or
    /// `-i` still wins, coming later). The search runs in ned, as `rg --hidden --max-columns=1000
    /// --smart-case -g !TAGS -g '!*.{git,zip,…}'` with the standard ignore files, which these change; it
    /// takes `-i -s -S -F -I -m NUM -l -g GLOB -t TYPE -T TYPE -u --hidden --no-ignore`, and a search with
    /// any other flag runs the real rg (`grep.program`) with these first. A project's value applies to its
    /// buffers; a change applies to the searches opened from then on.
    pub FLAGS: Vec<Arc<str>> = "grep.flags", default Vec::new(), scopes GLOBAL | PROJECT,
        example vec![Arc::from("-s"), Arc::from("-g"), Arc::from("!*.min.js")];
}

fn build(cx: &mut Cx<'_>, ctx: &PickerContext) -> Result<SessionSpec, CmdError> {
    let Where { dir, .. } = scope(cx.editor(), ctx, NAME);
    let dirs = searched_dirs(cx.editor(), ctx, NAME, &dir);
    let label = search_label(cx.editor(), "Grep", &dirs);
    let flags = opt(cx.editor(), FLAGS, ctx.buffer, ctx.view);
    let syntax = input::regex_syntax(cx.editor());
    let fallback = external::Tool::rg(&dirs, &flags, syntax);
    let base = common_dir(&dirs);
    let roots_several = dirs.len() > 1;
    // An export's header names the directories searched, not the one that holds them.
    let place = roots_several.then(|| SearchPlace::Dirs(dirs.clone()));
    let mut live = Searched::default();
    let search = Search {
        budget: cx.services().cpu.budget(),
        core: cx.services().core.clone(),
        base: base.clone(),
        unsaved: unsaved(cx.editor(), &mut live),
        roots: dirs,
        flags,
        syntax,
    };
    let produce: ProduceFn = Arc::new(move |req, sink| search.run(req, sink));
    let source = InProcSource::new(NAME, Category::Location, produce, true);
    let source = external::Fallback::new(Rc::new(source), fallback).with_unsaved(live);
    Ok(SessionSpec {
        // Hits are named from `base`, which an export resolves them against.
        dir: Some(base),
        place,
        min_query_chars: 2,
        sort: SortOrder::Groups,
        initial: region_seed(cx.editor(), ctx),
        history: Some(Arc::from(HISTORY)),
        // The session records each search once, but saved history can contain duplicates.
        history_view: Some(HistoryView::each_once()),
        require_match: true,
        keymap: Some(Arc::from(super::prompt::SEARCH_MAP)),
        group_paths: true,
        // Inline `-l` must not affect export.
        inline_options: vec![Arc::from("-l")],
        ..SessionSpec::new(label, Rc::new(source))
    })
}

fn unsaved(ed: &mut Editor, live: &mut Searched) -> Vec<(PathBuf, Text, Arc<Stat>)> {
    ned_core::files::marks::unsaved(ed)
        .into_iter()
        .filter_map(|id| {
            ed.flush(id);
            let buffer = ed.buffers.get(id)?;
            let file = buffer.file.as_ref()?;
            // The walk checks file identity. A root can use a different symlink from the visit.
            if ned_platform::fs::ssh::is_remote(&file.path) {
                return None;
            }
            live.insert(id, (buffer.version(), buffer.text().clone()));
            // During a conflict file.stat describes the other writer's revision.
            // Keep the draft searchable without authorizing writes to that revision.
            let stat = if ned_core::files::sync::state(ed, id)
                .is_some_and(|s| s.conflict().is_some() || s.disk_differs())
            {
                Stat::default()
            } else {
                file.stat.clone().unwrap_or_default()
            };
            Some((file.path.clone(), buffer.text().clone(), Arc::new(stat)))
        })
        .collect()
}

struct Search {
    budget: CpuBudget,
    core: CoreSender,
    base: PathBuf,
    roots: Vec<PathBuf>,
    unsaved: Vec<(PathBuf, Text, Arc<Stat>)>,
    flags: Vec<Arc<str>>,
    syntax: Syntax,
}

impl Search {
    fn run(&self, req: &SourceRequest, sink: &CandidateSink) {
        if input::words(&req.input).next().is_none() {
            return;
        }
        let options: Vec<Arc<str>> = self.flags.iter().chain(req.options.iter()).cloned().collect();
        let typed = session::split_flags(&options, MAPPED, VALUED);
        let Typed {
            grep: options,
            files_with_matches,
        } = match options_for(&typed) {
            Ok(typed) => typed,
            Err(message) => return self.report(req, message),
        };
        let query = match query(&req.input, self.syntax, &options) {
            Ok(query) => query,
            Err(err) => return self.report(req, err.to_string()),
        };
        let roots: Vec<&Path> = self.roots.iter().map(PathBuf::as_path).collect();
        let out = |batch: GrepBatch, stat: &Arc<Stat>| {
            let Some(first) = batch.hits.first() else { return };
            let file = self.shown(&first.path);
            let candidates = batch
                .hits
                .iter()
                .map(|hit| {
                    let mut row = if files_with_matches {
                        file_candidate(&query, hit, Arc::clone(&file))
                    } else {
                        candidate(&query, hit, Arc::clone(&file))
                    };
                    row.grep_stat = Some(Arc::clone(stat));
                    row
                })
                .collect();
            // The cancellation token stops the search when the session moves on.
            let _ = sink.push_blocking(CandidateBatch(candidates));
        };
        match ned_search::grep::grep_with_sources(
            &roots,
            &query,
            &options,
            &self.unsaved,
            Some(&self.budget),
            &req.cancel,
            &out,
        ) {
            Ok(()) | Err(WalkError::Cancelled) => {}
            Err(err) => self.report(req, err.to_string()),
        }
    }

    fn shown(&self, path: &Path) -> Arc<str> {
        Arc::from(path.strip_prefix(&self.base).unwrap_or(path).to_string_lossy())
    }

    fn report(&self, req: &SourceRequest, message: String) {
        let message = format!("rg: {message}");
        let logged = message.clone();
        self.core
            .apply("complete.rg", move |cx| cx.editor().messages.push(logged));
        req.failed(&self.core, message);
    }
}

fn query(input: &str, syntax: Syntax, options: &GrepOptions) -> Result<GrepQuery, RegexError> {
    let words = input::words(input)
        .map(|word| {
            if options.fixed_strings {
                Ok(word.to_owned())
            } else {
                input::to_ned_regex(word, syntax)
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    GrepQuery::new(&words, options)
}

pub(super) fn highlight_query(terms: &[String], flags: &[Arc<str>]) -> Option<GrepQuery> {
    let mut options = options_for(flags).ok()?.grep;
    // A multi-term search already escaped any literals when composing the lookaheads.
    options.fixed_strings = false;
    let words: Vec<_> = terms.iter().map(String::as_str).collect();
    GrepQuery::new(&words, &options).ok()
}

fn candidate(query: &GrepQuery, hit: &GrepHit, file: Arc<str>) -> Candidate {
    let mut text = format!("{file}:{}:", hit.line_number);
    let prefix = text.len();
    let mut highlights = SmallVec::new();
    let matched = if hit.omitted {
        text.push_str(OMITTED);
        hit.omitted_match.clone()
    } else {
        let decoded = String::from_utf8_lossy(&hit.line);
        let shown = decoded.trim_end_matches(['\n', '\r']);
        text.push_str(shown);
        let spans = query.highlight(&hit.line);
        // Lossy decoding can shift byte offsets.
        if matches!(decoded, Cow::Borrowed(_)) {
            highlights = shifted(&spans, prefix, shown.len());
        }
        spans.into_iter().next()
    };
    Candidate::new(text)
        .with_group(file)
        .with_target(target(hit, matched))
        .with_highlights(highlights)
}

fn file_candidate(query: &GrepQuery, hit: &GrepHit, file: Arc<str>) -> Candidate {
    let matched = if hit.omitted {
        hit.omitted_match.clone()
    } else {
        query.highlight(&hit.line).into_iter().next()
    };
    Candidate::new(file).as_path().with_target(target(hit, matched))
}

fn target(hit: &GrepHit, matched: Option<Range<usize>>) -> Target {
    let line = u32::try_from(hit.line_number).unwrap_or(u32::MAX);
    let col = |at: usize| LocPos::LineCol {
        line,
        col: u32::try_from(at).unwrap_or(u32::MAX),
        unit: ColumnUnit::Byte,
    };
    Target::Location {
        file: FileRef::Path(hit.path.to_path_buf()),
        at: col(matched.as_ref().map_or(0, |m| m.start)),
        end: matched.map(|m| col(m.end)),
    }
}

pub(super) fn shifted(spans: &[Range<usize>], prefix: usize, len: usize) -> SmallVec<[Range<u32>; 2]> {
    spans
        .iter()
        .filter(|span| span.start < len)
        .filter_map(|span| {
            let start = u32::try_from(prefix + span.start).ok()?;
            let end = u32::try_from(prefix + span.end.min(len)).ok()?;
            Some(start..end)
        })
        .collect()
}

#[derive(Debug)]
struct Typed {
    grep: GrepOptions,
    files_with_matches: bool,
}

fn options_for(options: &[Arc<str>]) -> Result<Typed, String> {
    let mut grep = GrepOptions::default();
    let mut files_with_matches = false;
    let mut words = options.iter().map(|o| &**o);
    while let Some(word) = words.next() {
        match word {
            "-i" | "--ignore-case" => grep.case = CaseMode::Fold,
            "-s" | "--case-sensitive" => grep.case = CaseMode::Exact,
            "-S" | "--smart-case" => grep.case = CaseMode::Smart,
            "-F" | "--fixed-strings" => grep.fixed_strings = true,
            "-l" | "--files-with-matches" => files_with_matches = true,
            flag if session::IGNORE_OFF.contains(&flag) => grep.ignore = ned_search::walk::IgnoreMode::None,
            _ => {
                if let Some(count) = flag_value(word, "-m", "--max-count", &mut words) {
                    let flag = if word.starts_with("--") {
                        "--max-count"
                    } else {
                        "-m"
                    };
                    let count = count
                        .parse()
                        .map_err(|_| format!("{flag} {count}: not a number"))?;
                    grep.max_count = Some(count);
                } else if let Some(glob) = flag_value(word, "-g", "--glob", &mut words) {
                    grep.globs.push(glob.to_owned());
                } else if let Some(kind) = flag_value(word, "-t", "--type", &mut words) {
                    grep.types.push((kind.to_owned(), false));
                } else if let Some(kind) = flag_value(word, "-T", "--type-not", &mut words) {
                    grep.types.push((kind.to_owned(), true));
                }
            }
        }
    }
    // `-l` needs just the first hit per file, but `-m 0` still wins.
    if files_with_matches {
        grep.max_count = Some(grep.max_count.map_or(1, |count| count.min(1)));
    }
    Ok(Typed {
        grep,
        files_with_matches,
    })
}

/// rg strips one `=` from joined short flag values (`-g=*.c` means `-g *.c`).
pub(super) fn flag_value<'a>(
    word: &'a str,
    short: &str,
    long: &str,
    rest: &mut impl Iterator<Item = &'a str>,
) -> Option<&'a str> {
    let value = option_value(word, short, long, rest)?;
    let joined = word != short && !word.starts_with("--");
    Some(if joined {
        value.strip_prefix('=').unwrap_or(value)
    } else {
        value
    })
}

/// Classify the requested output without the inline layout's implicit `-l`.
pub fn output(flags: &[Arc<str>], input: &str) -> external::RgOutput {
    let options: Vec<Arc<str>> = flags
        .iter()
        .cloned()
        .chain(input::parse(input, true).options)
        .collect();
    external::rg_output(&session::split_flags(&options, MAPPED, VALUED))
}

pub fn flags_in(ed: &Editor, dir: &Path) -> Vec<Arc<str>> {
    let scope = match ned_core::project::root::cached_root(ed, dir).flatten() {
        Some(root) => OptScope::Project(root.dir),
        None => OptScope::Global,
    };
    ed.reg
        .options
        .id(FLAGS.name)
        .and_then(|id| Vec::<Arc<str>>::from_value(&effective(ed, id, &scope)))
        .unwrap_or_default()
}

pub(crate) async fn grep_in(core: &AsyncCx, inv: &Invocation, asker: Asker, dir: PathBuf) -> CmdResult {
    let (dir, asker) = if matches!(inv.prefix, Prefix::Universal(_)) {
        let ((dir, _), asker) = fd::run_in(core, inv, asker, NAME).await?;
        (dir, asker)
    } else {
        (dir, asker)
    };
    let at = Where { dir, wide: false };
    match pick_in(core, asker, NAME, at).await? {
        Choice::Candidate(Candidate {
            target: Some(target), ..
        }) => visit::jump(core, inv, &target).await,
        _ => Ok(()),
    }
}

fn grep_project(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (root, asker) = project_root(&core, &inv).await?;
        grep_in(&core, &inv, asker, root).await
    })
}

fn grep_here(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let here = buffer_dir(&core, &inv)?;
        grep_in(&core, &inv, Asker::of(&inv), here).await
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)?;
    session::define_picker(
        reg,
        PickerDef {
            name: Arc::from(NAME),
            build: Rc::new(build),
        },
    )?;
    command(
        reg,
        "grep.project",
        "Search the current project's files for lines matching every word (rg).",
        grep_project,
    )?;
    command(
        reg,
        "grep.here",
        "Search the files below the current directory for lines matching every word (rg).",
        grep_here,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(words: &[&str]) -> Result<Typed, String> {
        let words: Vec<Arc<str>> = words.iter().map(|w| Arc::from(*w)).collect();
        options_for(&session::split_flags(&words, MAPPED, VALUED))
    }

    fn options(words: &[&str]) -> GrepOptions {
        typed(words).expect("options rg maps").grep
    }

    #[test]
    fn globs_are_overrides_and_types_go_to_the_walk() {
        let args = ["-ig", "-iF", "-g", "-u"].map(Arc::from);
        let split = session::split_flags(&args, MAPPED, VALUED);
        let parsed = options_for(&split).expect("glob values");
        assert_eq!(
            &parsed.grep.globs[GrepOptions::default().globs.len()..],
            ["-iF", "-u"]
        );
        assert!(!parsed.grep.fixed_strings);
        assert_eq!(parsed.grep.ignore, ned_search::walk::IgnoreMode::Standard);
        let grep = options(&["-g", "*.c", "--glob=!vendor", "-trust", "-T", "md"]);
        let added: Vec<&str> = grep
            .globs
            .iter()
            .skip(GrepOptions::default().globs.len())
            .map(String::as_str)
            .collect();
        assert_eq!(added, ["*.c", "!vendor"]);
        assert_eq!(
            grep.types,
            vec![("rust".to_owned(), false), ("md".to_owned(), true)]
        );
        let joined = options(&["-g=*.h", "-t=c", "-T=md"]);
        assert_eq!(joined.globs.last().map(String::as_str), Some("*.h"));
        assert_eq!(
            joined.types,
            vec![("c".to_owned(), false), ("md".to_owned(), true)]
        );
    }
}
