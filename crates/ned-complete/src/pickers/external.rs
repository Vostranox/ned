// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! External `rg` and `fd` searches for remote directories and flags the in-process engine cannot map.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use ned_base::{BatchLimits, BufferId, CancelToken, ColumnUnit, Prio, ViewId, batch_reader};
use ned_core::command::cancellable;
use ned_core::exec::{expand_home, program_applier};
use ned_core::list::index::{FileRef, LocPos, Target};
use ned_core::list::line_targets::{Searched, disk_versions};
use ned_core::option::opt;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::CoreSender;
use ned_core::shell::{self, ShellKind};
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_platform::path::{Style, into_shown, shown_in};
use ned_proc::output::batch::BatchingSink;
use ned_proc::{
    Capture, EnvPolicy, ExitInfo, ExitStatus, JobSpec, Jobs, OutputBatch, OutputSink, OutputStream,
};
use ned_search::grep::{GrepHit, GrepQuery};
use ned_search::regex::Syntax;

use super::{common_dir, fd, rg};
use crate::input;
use crate::session;
use crate::source::process::{ProcessCommand, next_record, record};
use crate::source::{Candidate, CandidateBatch, CandidateSink, Category, Source, SourceRequest};

ned_core::declare_options! {
    /// The rg program. A path (`~` is your home directory), or a name looked up in `PATH` (`env.path_prepend`
    /// included). `grep.project` and `grep.here` search in ned and run it only for a search with a typed flag
    /// ned does not map (`\[grep.project]`, then `foo -C 2`), with your `grep.flags` before the typed ones; `rg` when empty. A
    /// change applies to the searches started from then on.
    pub RG_PROGRAM: Arc<str> = "grep.program", default Arc::from("rg"), scopes GLOBAL,
        example Arc::from("~/bin/rg"), apply program_applier("rg");
    /// The fd program. A path (`~` is your home directory), or a name looked up in `PATH` (`env.path_prepend`
    /// included). `file.find_project` and `file.find_here` list in ned and run it only for a search with a
    /// typed flag ned does not map (`\[file.find_project]`, then `x --changed-within 1d`), with your `fd.flags` before the typed ones;
    /// `fd` when empty. A change applies to the searches started from then on.
    pub FD_PROGRAM: Arc<str> = "fd.program", default Arc::from("fd"), scopes GLOBAL,
        example Arc::from("~/bin/fd"), apply program_applier("fd");
}

const RG_BASE: &[&str] = &[
    "--line-buffered",
    "--color=never",
    "--smart-case",
    "--with-filename",
    "--line-number",
    "--search-zip",
    "--hidden",
    "-g",
    "!TAGS",
    "-g",
    "!*.{git,zip,tar,gz,tgz,bz2,tbz2,xz,txz,zst,tzst,7z,rar,lz4,lzma,Z,jar,war}",
];

const FD_BASE: &[&str] = &["--color=never", "--hidden", "--prune", "--exclude", ".git"];

/// A zero in a short flag cluster counts until a flag takes the rest as its value, as in `-d10`.
fn fd_print0(word: &str) -> bool {
    word == "--print0"
        || word.strip_prefix('-').is_some_and(|letters| {
            letters
                .chars()
                .take_while(|&c| {
                    !matches!(c, '-' | 'j' | 'S' | 'x' | 'X' | 'c')
                        && !fd::VALUED.iter().any(|(short, _)| short.ends_with(c))
                })
                .any(|c| c == '0')
        })
}

/// Request NUL separators once so a newline in a file name cannot split a result.
fn fd_base(options: &[Arc<str>]) -> impl Iterator<Item = &'static str> {
    let nul = session::flag_words(options, fd::VALUED).any(|(word, flag)| flag && fd_print0(word));
    FD_BASE.iter().copied().chain((!nul).then_some("--print0"))
}

/// Cached `index.files` commands may use a custom `fd.program`. Recognize them by their arguments.
pub fn fd_lists_with_nul(command: &str) -> bool {
    let Ok(words) = ned_platform::env::shell::split(command) else {
        return false;
    };
    let last = words.rsplit(|w| w == "|").next().unwrap_or_default();
    let mut words = last.iter().map(String::as_str).skip_while(|w| *w == "&");
    let Some(program) = words.next() else {
        return false;
    };
    let fd = matches!(ned_platform::env::shell::program_name(program), "fd" | "fdfind")
        || words.clone().take(FD_BASE.len()).eq(FD_BASE.iter().copied());
    fd && words.any(fd_print0)
}

pub fn fd_command_line(ed: &Editor, env: &EnvPolicy, buffer: BufferId, dir: &Path) -> String {
    let program = opt(ed, FD_PROGRAM, buffer, ViewId::default());
    let flags = opt(ed, fd::FLAGS, buffer, ViewId::default());
    let kind = shell::kind(ed, env, buffer, dir);
    let program = fd_program(&program);
    let program = ned_platform::path::shown_in(program, ned_platform::path::Style::HOST);
    let program = match program.strip_prefix("~/") {
        Some(_) if !kind.home_prefix() => expand_home(&program).to_string_lossy().into_owned(),
        _ => program.to_string(),
    };
    fd_command(kind, &program, &flags, output_style(dir))
}

fn fd_program(program: &str) -> &str {
    match program.trim() {
        "" => "fd",
        name => name,
    }
}

/// Leave `~/` outside the quotes for the shell to expand.
fn fd_command(kind: ShellKind, program: &str, flags: &[Arc<str>], style: Style) -> String {
    let program = match program.strip_prefix("~/") {
        Some(rest) => format!("~/{}", kind.quote(rest)),
        None => kind.command_word(program),
    };
    let words = fd_base(flags).chain(["--type", "file"]);
    std::iter::once(program)
        .chain(words.map(|word| kind.quote(word)))
        .chain(flags.iter().map(|flag| kind.quote(flag)))
        .chain(style.search_path_args().iter().map(|flag| kind.quote(flag)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A search running on an SSH or WSL host prints that host's POSIX paths.
fn output_style(cwd: &Path) -> Style {
    if ned_platform::fs::ssh::is_remote(cwd) {
        Style::Unix
    } else {
        Style::HOST
    }
}

const STDERR_KEPT: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Rg,
    Fd,
}

impl Kind {
    fn program(self) -> &'static str {
        match self {
            Kind::Rg => "rg",
            Kind::Fd => "fd",
        }
    }

    fn flags(self) -> (&'static [&'static str], &'static [(&'static str, &'static str)]) {
        match self {
            Kind::Rg => (&RG_FLAGS, &RG_VALUED),
            Kind::Fd => (fd::MAPPED, fd::VALUED),
        }
    }
}

pub(crate) struct Tool {
    kind: Kind,
    dirs: Vec<PathBuf>,
    /// Hits are relative to the deepest directory containing all search roots.
    base: PathBuf,
    flags: Vec<Arc<str>>,
    syntax: Syntax,
}

impl Tool {
    pub(crate) fn rg(dirs: &[PathBuf], flags: &[Arc<str>], syntax: Syntax) -> Tool {
        Tool::new(Kind::Rg, dirs, flags, syntax)
    }

    pub(crate) fn fd(dirs: &[PathBuf], flags: &[Arc<str>], syntax: Syntax) -> Tool {
        Tool::new(Kind::Fd, dirs, flags, syntax)
    }

    fn new(kind: Kind, dirs: &[PathBuf], flags: &[Arc<str>], syntax: Syntax) -> Tool {
        Tool {
            kind,
            dirs: dirs.to_vec(),
            base: common_dir(dirs),
            flags: flags.to_vec(),
            syntax,
        }
    }

    fn options(&self, options: &[Arc<str>]) -> Vec<Arc<str>> {
        self.flags.iter().chain(options).cloned().collect()
    }

    pub(crate) fn needed(&self, options: &[Arc<str>]) -> Result<bool, String> {
        let (mapped, valued) = self.kind.flags();
        let all = self.options(options);
        let split = session::split_flags(&all, mapped, valued);
        // Check before appending our own arguments, which could become the missing value.
        if let Some((flag, true)) = session::flag_words(&split, valued).last()
            && valued.iter().any(|&(short, long)| flag == short || flag == long)
        {
            return Err(format!("{}: {flag} requires a value", self.kind.program()));
        }
        let unmapped = match self.kind {
            Kind::Rg => session::unmapped_flag(&split, rg::MAPPED, rg::VALUED),
            Kind::Fd => session::unmapped_flag(&split, fd::MAPPED, fd::VALUED),
        };
        Ok(ned_platform::fs::ssh::is_remote(&self.base) || unmapped.is_some())
    }

    /// Pass paths outside option parsing because a directory can be named `--pre=…`.
    fn paths(&self) -> impl Iterator<Item = OsString> + '_ {
        self.dirs.iter().map(|dir| match dir.strip_prefix(&self.base) {
            Ok(rel) if rel.as_os_str().is_empty() => OsString::from("."),
            Ok(rel) => rel.as_os_str().to_owned(),
            Err(_) => dir.as_os_str().to_owned(),
        })
    }

    /// Compile the same expressions for rg's lookaheads and the highlighted jump targets.
    fn terms(&self, input: &str, options: &[Arc<str>]) -> Result<Vec<String>, String> {
        let (_, valued) = self.kind.flags();
        let flags = || session::flag_words(options, valued).filter_map(|(o, flag)| flag.then_some(o));
        let fixed = flags().any(is_fixed);
        let glob = flags().any(|o| matches!(o, "-g" | "--glob"));
        let mut words = input::words(input)
            .map(|word| {
                // `-g` makes fd's search term a glob, but only filters paths in rg.
                if fixed || (glob && self.kind == Kind::Fd) {
                    Ok(word.to_owned())
                } else {
                    input::to_ned_regex(word, self.syntax).map_err(|err| err.to_string())
                }
            })
            .collect::<Result<Vec<String>, String>>()?;
        if self.kind == Kind::Rg && words.len() > 1 {
            let whole = flags().any(is_word);
            for word in &mut words {
                if fixed {
                    *word = pcre_literal(word);
                }
                if whole {
                    *word = format!(r"(?<!\w)(?:{word})(?!\w)");
                }
            }
        }
        Ok(words)
    }

    fn args(&self, req: &SourceRequest, style: Style) -> Result<Vec<OsString>, String> {
        let given = self.options(&req.options);
        let (mapped, valued) = self.kind.flags();
        let options = session::split_flags(&given, mapped, valued);
        let flags = || session::flag_words(&options, valued).filter_map(|(o, flag)| flag.then_some(o));
        let fixed = flags().any(is_fixed);
        let words = self.terms(&req.input, &options)?;
        let mut args: Vec<OsString> = Vec::new();
        match self.kind {
            Kind::Rg => {
                args.extend(RG_BASE.iter().map(OsString::from));
                // Apply word and literal matching to each term, not to the zero-width AND.
                let anded = words.len() > 1;
                args.extend(
                    session::flag_words(&options, valued)
                        .filter(|(o, flag)| !(anded && *flag && (is_fixed(o) || is_word(o))))
                        .map(|(o, _)| OsString::from(o)),
                );
                args.extend(style.search_path_args().iter().map(OsString::from));
                // Keep file names separate from messages, even with typed output flags.
                match rg_output(&options) {
                    RgOutput::Json => args.push("--json".into()),
                    RgOutput::Files => args.push("--null".into()),
                    RgOutput::Counts => args.extend(["--with-filename", "--null"].map(OsString::from)),
                }
                let engine = flags().any(|o| matches!(o, "-P" | "--pcre2") || o.starts_with("--engine"));
                if words.len() == 1 && !fixed && !engine {
                    // Let rg switch to PCRE2 for lookarounds.
                    args.push(OsString::from("--engine=auto"));
                }
                args.extend(rg_pattern(&words));
                args.push(OsString::from("--"));
                // rg reads its standard input for the path `-`.
                args.extend(self.paths().map(|p| if p == "-" { "./-".into() } else { p }));
            }
            Kind::Fd => {
                args.extend(fd_base(&options).map(OsString::from));
                if !flags().any(|o| o.starts_with("-t") || o.starts_with("--type")) {
                    args.extend(["--type", "file"].map(OsString::from));
                }
                args.extend(options.iter().map(|o| OsString::from(&**o)));
                args.extend(style.search_path_args().iter().map(OsString::from));
                for path in self.paths() {
                    let mut arg = OsString::from("--search-path=");
                    arg.push(path);
                    args.push(arg);
                }
                for word in words.iter().skip(1) {
                    args.push(OsString::from("--and"));
                    args.push(OsString::from(word));
                }
                args.push(OsString::from("--"));
                args.extend(words.first().map(OsString::from));
            }
        }
        Ok(args)
    }

    fn parser(&self, req: &SourceRequest) -> Parser {
        // With a shown separator already at the end, joining a relative name keeps that spelling.
        let base = into_shown(self.base.join(""));
        if self.kind == Kind::Fd {
            return Parser::Paths(base);
        }
        let options = self.options(&req.options);
        let split = session::split_flags(&options, &RG_FLAGS, &RG_VALUED);
        match rg_output(&split) {
            RgOutput::Files => Parser::Files(base),
            RgOutput::Counts => Parser::Counts { base, path: None },
            RgOutput::Json => {
                // An AND of several words is a zero-width lookahead. Highlight the words themselves.
                let highlight = if input::words(&req.input).nth(1).is_some() {
                    self.terms(&req.input, &split)
                        .ok()
                        .and_then(|terms| rg::highlight_query(&terms, &split))
                } else {
                    None
                };
                Parser::Json(Box::new(RgLines {
                    base,
                    highlight,
                    max_columns: max_columns(&split),
                    file: None,
                }))
            }
        }
    }

    fn lines(&self, req: SourceRequest, style: Style, sink: CandidateSink, core: CoreSender) -> Lines {
        let parser = self.parser(&req);
        Lines {
            name: self.kind.program(),
            style,
            separator: record_separator(&parser),
            parser,
            req,
            sink,
            core,
            line: Vec::new(),
            errors: Vec::new(),
            batch: Vec::new(),
        }
    }

    fn spawn(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) {
        let core = cx.services().core.clone();
        let cwd = ned_platform::remote::wsl::job_dir(ned_platform::remote::wsl::Feature::Search, &self.base);
        let style = output_style(&cwd);
        let args = match self.args(&req, style) {
            Ok(args) => args,
            Err(message) => {
                let message = format!("{}: {message}", self.kind.program());
                req.failed(&core, message);
                sink.close();
                return;
            }
        };
        let name = self.kind.program();
        let spec = search_job(
            &cx.services().jobs,
            name,
            args,
            cwd.into_owned(),
            Capture::Stream,
            &req.cancel,
        );
        let lines = self.lines(req, style, sink, core);
        // The request token stops the job and the sink receives its exit status.
        let _ = cx.services().jobs.spawn(spec, Box::new(lines));
    }
}

/// The project picker needs all the names before it can strip their common parent.
pub(super) fn file_listing(jobs: &Jobs, root: &Path, wide: bool, cancel: &CancelToken) -> JobSpec {
    let cwd = ned_platform::remote::wsl::job_dir(ned_platform::remote::wsl::Feature::Search, root);
    let mut args: Vec<_> = fd_base(&[])
        .chain(["--type", "file", "--type", "symlink"])
        .map(OsString::from)
        .collect();
    if wide {
        args.push("--no-ignore".into());
    }
    args.extend(output_style(&cwd).search_path_args().iter().map(OsString::from));
    let capture = Capture::Collect {
        limit: ned_git::cli::OUTPUT_LIMIT,
    };
    search_job(jobs, "fd", args, cwd.into_owned(), capture, cancel)
}

fn search_job(
    jobs: &Jobs,
    name: &str,
    args: Vec<OsString>,
    cwd: PathBuf,
    capture: Capture,
    cancel: &CancelToken,
) -> JobSpec {
    ProcessCommand {
        program: jobs.program(OsStr::new(name)),
        args,
        // A WSL search runs in the distribution unless `wsl.run_inside` leaves search out and Windows
        // can use the share. Relative names refer to the same files either way.
        cwd,
    }
    .job(capture, cancel)
}

/// Ask the host for literal matches. The editor checks the language's symbol boundaries,
/// so the host needs no PCRE2 support.
fn symbol_job(jobs: &Jobs, root: &Path, name: &str, cancel: &CancelToken) -> JobSpec {
    let cwd = ned_platform::remote::wsl::job_dir(ned_platform::remote::wsl::Feature::Search, root);
    let mut args: Vec<_> = RG_BASE.iter().map(OsString::from).collect();
    args.extend(output_style(&cwd).search_path_args().iter().map(OsString::from));
    args.extend(
        [
            "--case-sensitive",
            "--fixed-strings",
            "--json",
            "-e",
            name,
            "--",
            ".",
        ]
        .map(OsString::from),
    );
    search_job(jobs, "rg", args, cwd.into_owned(), Capture::Stream, cancel)
}

struct SymbolLines<F> {
    base: PathBuf,
    style: Style,
    line: Vec<u8>,
    errors: Vec<u8>,
    invalid: bool,
    hit: F,
}

impl<F: FnMut(GrepHit)> SymbolLines<F> {
    fn new(root: &Path, style: Style, hit: F) -> Self {
        Self {
            base: into_shown(root.join("")),
            style,
            line: Vec::new(),
            errors: Vec::new(),
            invalid: false,
            hit,
        }
    }

    fn push(&mut self, stream: OutputStream, bytes: &[u8], cancel: &CancelToken) {
        if stream == OutputStream::Stderr {
            let room = STDERR_KEPT.saturating_sub(self.errors.len());
            self.errors.extend_from_slice(&bytes[..room.min(bytes.len())]);
            return;
        }
        for part in bytes.split_inclusive(|b| *b == b'\n') {
            if cancel.is_cancelled() {
                return;
            }
            self.line.extend_from_slice(part);
            if part.ends_with(b"\n") {
                if self.record().is_none() {
                    self.invalid = true;
                }
                self.line.clear();
            }
        }
    }

    fn record(&mut self) -> Option<()> {
        let message: serde_json::Value = serde_json::from_slice(&self.line).ok()?;
        match message["type"].as_str()? {
            "begin" | "end" | "summary" => return Some(()),
            "match" => {}
            _ => return None,
        }
        let data = &message["data"];
        let path = json_bytes(&data["path"])?;
        // The job searches ".". Keep the virtual root even when it ran on a Windows share.
        let target = if self.style == Style::Unix && path.starts_with(b"/") {
            let host = ned_platform::fs::ssh::RemoteName::parse(&self.base)?;
            host.with_path(&ned_platform::remote::names::host_path_of_bytes(&path))
                .to_path()
        } else {
            reported_path(&self.base, &path, self.style)?.1
        };
        let lines = json_bytes(&data["lines"])?;
        let line = lines.strip_suffix(b"\n").unwrap_or(&lines);
        (self.hit)(GrepHit {
            path: Arc::from(target),
            line_number: data["line_number"].as_u64()?,
            line: line.strip_suffix(b"\r").unwrap_or(line).to_vec(),
            omitted: false,
            omitted_match: None,
        });
        Some(())
    }

    fn failure(&self, info: &ExitInfo, cancel: &CancelToken) -> Option<String> {
        failure("rg", info, &self.errors, cancel).or_else(|| {
            (self.invalid || !self.line.is_empty()).then(|| "rg: incomplete result record".to_owned())
        })
    }
}

/// A failed job can still have yielded useful hits.
pub(crate) async fn symbol_lines(
    core: &AsyncCx,
    root: &Path,
    name: &str,
    cancel: &CancelToken,
    hit: impl FnMut(GrepHit) + Send + 'static,
) -> Result<Option<String>, CmdError> {
    let jobs = &core.services().jobs;
    let spec = symbol_job(jobs, root, name, cancel);
    let mut lines = SymbolLines::new(root, output_style(&spec.cwd), hit);
    let (sink, mut output) = batch_reader(BatchLimits::BYTES);
    let handle = jobs.spawn(spec, Box::new(BatchingSink::new(sink)));
    let guard = handle.terminate_on_drop();
    while let Some(batch) = cancellable(cancel, output.recv()).await? {
        lines = core
            .services()
            .cpu
            .run(Prio::Interactive, cancel.clone(), move |token| {
                for chunk in batch.chunks() {
                    lines.push(chunk.stream, &chunk.bytes, token);
                }
                lines
            })
            .await?;
    }
    let info = cancellable(cancel, handle.exited()).await?;
    guard.disarm();
    cancel.check()?;
    Ok(lines.failure(&info, cancel))
}

fn is_fixed(o: &str) -> bool {
    matches!(o, "-F" | "--fixed-strings")
}

fn is_word(o: &str) -> bool {
    matches!(o, "-w" | "--word-regexp")
}

/// PCRE2 lookaheads require every word on the same line, in any order.
fn rg_pattern(words: &[String]) -> Vec<OsString> {
    match words {
        [] => Vec::new(),
        [word] => vec![OsString::from("-e"), OsString::from(word)],
        _ => {
            let ahead: String = words.iter().map(|w| format!("(?=.*(?:{w}))")).collect();
            vec![
                OsString::from("-P"),
                OsString::from("-e"),
                OsString::from(format!("^{ahead}")),
            ]
        }
    }
}

fn pcre_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 2);
    for c in text.chars() {
        if c.is_ascii_punctuation() {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// rg supports JSON for hits and context. File lists and counts use NUL after each name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RgOutput {
    Json,
    Files,
    Counts,
}

// A flag can be part of a cluster even when it requires the real rg.
static RG_FLAGS: LazyLock<Vec<&str>> = LazyLock::new(|| [rg::MAPPED, &["-w", "-c", "-z", "-P"]].concat());
static RG_VALUED: LazyLock<Vec<(&str, &str)>> = LazyLock::new(|| {
    [
        rg::VALUED,
        &[
            ("-e", "--regexp"),
            ("-f", "--file"),
            ("-E", "--encoding"),
            ("-j", "--threads"),
            ("-G", "--glob-not"),
            ("-d", "--max-depth"),
            ("-A", "--after-context"),
            ("-B", "--before-context"),
            ("-C", "--context"),
            ("-M", "--max-columns"),
            ("-r", "--replace"),
        ],
    ]
    .concat()
});

pub(super) fn rg_output(options: &[Arc<str>]) -> RgOutput {
    // A short flag with a value ends a cluster. Its value can itself look like an output flag.
    let mut output = RgOutput::Json;
    for (word, flag) in session::flag_words(options, &RG_VALUED) {
        if !flag {
            continue;
        }
        match word {
            "--files-with-matches" | "--files-without-match" | "--files" => output = RgOutput::Files,
            "--count" | "--count-matches" => output = RgOutput::Counts,
            _ if word.starts_with('-') && !word.starts_with("--") => {
                for letter in word[1..].chars() {
                    match letter {
                        'l' => output = RgOutput::Files,
                        'c' => output = RgOutput::Counts,
                        c if RG_VALUED.iter().any(|(short, _)| short.ends_with(c)) => break,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    output
}

/// The JSON printer ignores `--max-columns`. Keep the picker's limit on the displayed text.
fn max_columns(options: &[Arc<str>]) -> Option<usize> {
    let mut limit = ned_search::grep::GrepOptions::default().max_columns;
    let mut words = session::flag_words(options, &RG_VALUED);
    while let Some((word, flag)) = words.next() {
        if !flag {
            continue;
        }
        if let Some(value) = rg::flag_value(word, "-M", "--max-columns", &mut words.by_ref().map(|(s, _)| s))
        {
            limit = value.parse().ok().filter(|&n| n > 0);
        }
    }
    limit
}

fn record_separator(parser: &Parser) -> u8 {
    match parser {
        Parser::Json(_) => b'\n',
        Parser::Paths(_) | Parser::Files(_) | Parser::Counts { .. } => 0,
    }
}

pub(crate) struct Fallback {
    inner: Rc<dyn Source>,
    tool: Tool,
    /// A background walk can outlive the query that started it.
    external: Cell<bool>,
    unsaved: Searched,
    searched: RefCell<Option<Searched>>,
}

impl Fallback {
    pub(crate) fn new(inner: Rc<dyn Source>, tool: Tool) -> Fallback {
        Fallback {
            inner,
            tool,
            external: Cell::new(false),
            unsaved: Searched::default(),
            searched: RefCell::default(),
        }
    }

    pub(super) fn with_unsaved(mut self, live: Searched) -> Self {
        self.unsaved = live;
        self
    }
}

impl Source for Fallback {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn category(&self) -> Category {
        self.inner.category()
    }

    fn searched_buffers(&self) -> Option<Searched> {
        self.searched.borrow().clone()
    }

    fn narrow_key(&self) -> Option<char> {
        self.inner.narrow_key()
    }

    fn narrowing(&self) -> Vec<(char, Arc<str>)> {
        self.inner.narrowing()
    }

    fn listing_files(&self) -> Option<usize> {
        if self.external.get() {
            return None;
        }
        self.inner.listing_files()
    }

    fn is_async(&self) -> bool {
        self.inner.is_async()
    }

    fn debounce(&self) -> Duration {
        self.inner.debounce()
    }

    /// A filter such as `--changed-within 1d` can run without a search term.
    fn runs_on_options(&self, options: &[Arc<str>]) -> bool {
        self.inner.runs_on_options(options)
            || (self.tool.kind == Kind::Fd
                && matches!(self.tool.needed(options), Ok(true))
                && options.last().is_some_and(|o| !o.starts_with('-')))
    }

    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let external = match self.tool.needed(&req.options) {
            Ok(external) => external,
            Err(message) => {
                req.failed(&cx.services().core, message);
                sink.close();
                return Ok(());
            }
        };
        if req.picker.is_some() {
            self.external.set(external);
        }
        if self.tool.kind == Kind::Rg {
            let mut searched = disk_versions(cx.editor());
            if !external {
                searched.extend(self.unsaved.clone());
            }
            self.searched.replace(Some(searched));
        }
        if external {
            self.tool.spawn(cx, req, sink);
            Ok(())
        } else {
            self.inner.start(cx, req, sink)
        }
    }
}

/// Output batches can split a record. Keep its unfinished tail for the next read.
struct Lines {
    name: &'static str,
    style: Style,
    parser: Parser,
    separator: u8,
    req: SourceRequest,
    sink: CandidateSink,
    core: CoreSender,
    line: Vec<u8>,
    errors: Vec<u8>,
    batch: Vec<Candidate>,
}

impl Lines {
    fn take_line(&mut self, bytes: &[u8]) {
        let bytes = record(bytes, self.separator);
        let candidate = match &mut self.parser {
            Parser::Counts { base, path } => match path.take() {
                None => {
                    *path = Some(bytes.to_vec());
                    self.separator = b'\n';
                    None
                }
                Some(name) => {
                    self.separator = 0;
                    count_line(base, &name, bytes, self.style)
                }
            },
            Parser::Json(rg) => rg.json_line(bytes, self.style),
            Parser::Paths(base) => fd_line(base, bytes, self.style),
            Parser::Files(base) => fd_line(base, bytes, self.style).map(Candidate::as_path),
        };
        self.batch.extend(candidate);
    }

    fn flush(&mut self) {
        if self.batch.is_empty() {
            return;
        }
        let batch = CandidateBatch(std::mem::take(&mut self.batch));
        if self.sink.push_blocking(batch).is_err() {
            self.req.cancel.cancel();
        }
    }
}

enum Parser {
    /// A count is a NUL-terminated path followed by a line of digits.
    Counts {
        base: PathBuf,
        path: Option<Vec<u8>>,
    },
    Json(Box<RgLines>),
    Paths(PathBuf),
    Files(PathBuf),
}

struct RgLines {
    base: PathBuf,
    highlight: Option<GrepQuery>,
    max_columns: Option<usize>,
    file: Option<RgFile>,
}

struct RgFile {
    bytes: Vec<u8>,
    name: Arc<str>,
    target: PathBuf,
}

fn count_line(base: &Path, path: &[u8], count: &[u8], style: Style) -> Option<Candidate> {
    let count: u64 = std::str::from_utf8(count).ok()?.parse().ok()?;
    let (name, target) = reported_path(base, path, style)?;
    Some(
        Candidate::new(format!("{name}:{count}")).with_target(Target::Location {
            file: FileRef::Path(target),
            at: LocPos::Byte(0),
            end: None,
        }),
    )
}

impl RgLines {
    /// The JSON printer writes filesystem paths even with `--path-separator=/`.
    fn json_line(&mut self, bytes: &[u8], style: Style) -> Option<Candidate> {
        let message: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        let hit = match message["type"].as_str()? {
            "match" => true,
            "context" => false,
            _ => return None,
        };
        let data = &message["data"];
        let line = u32::try_from(data["line_number"].as_u64()?).ok()?;
        let path = json_bytes(&data["path"])?;
        let bytes = json_bytes(&data["lines"])?;
        let text = String::from_utf8_lossy(&bytes);
        let mut spans = Vec::new();
        for span in data["submatches"].as_array()? {
            let start = usize::try_from(span["start"].as_u64()?).ok()?;
            let end = usize::try_from(span["end"].as_u64()?).ok()?;
            spans.push(start..end);
        }
        let shown = text.trim_end_matches(['\r', '\n']);
        let mut col = spans.first().map_or(0, |span| span.start);
        let shown = if self.max_columns.is_some_and(|limit| shown.len() > limit) {
            spans.clear();
            rg::OMITTED
        } else {
            if matches!(text, Cow::Owned(_)) {
                spans.clear();
            } else if hit && let Some(query) = &self.highlight {
                spans = query.highlight(shown.as_bytes());
                if let Some(first) = spans.first() {
                    col = first.start;
                }
            }
            shown
        };
        let col = u32::try_from(col).ok()?;
        Some(self.file(&path, style)?.candidate(line, hit, col, shown, &spans))
    }

    fn file(&mut self, path: &[u8], style: Style) -> Option<&RgFile> {
        if self.file.as_ref().is_none_or(|file| file.bytes != path) {
            let (name, target) = reported_path(&self.base, path, style)?;
            self.file = Some(RgFile {
                bytes: path.to_vec(),
                name,
                target,
            });
        }
        self.file.as_ref()
    }
}

impl RgFile {
    fn candidate(
        &self,
        line: u32,
        hit: bool,
        col: u32,
        text: &str,
        spans: &[std::ops::Range<usize>],
    ) -> Candidate {
        let separator = if hit { ':' } else { '-' };
        let mut candidate_text = format!("{}:{line}{separator}", self.name);
        let prefix = candidate_text.len();
        candidate_text.push_str(text);
        let position = |col| LocPos::LineCol {
            line,
            col,
            unit: ColumnUnit::Byte,
        };
        let end = spans
            .iter()
            .find(|span| span.start == col as usize)
            .and_then(|span| u32::try_from(span.end).ok())
            .map(position);
        let target = Target::Location {
            file: FileRef::Path(self.target.clone()),
            at: position(col),
            end,
        };
        Candidate::new(candidate_text)
            .with_group(Arc::clone(&self.name))
            .with_target(target)
            .with_highlights(rg::shifted(spans, prefix, text.len()))
    }
}

/// An rg JSON string is either UTF-8 text or standard, padded base64 bytes.
fn json_bytes(field: &serde_json::Value) -> Option<Cow<'_, [u8]>> {
    if let Some(text) = field["text"].as_str() {
        return Some(Cow::Borrowed(text.as_bytes()));
    }
    let encoded = field["bytes"].as_str()?.as_bytes();
    let mut out = Vec::with_capacity(encoded.len() / 4 * 3);
    let digit = |c| {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        })
    };
    let (words, tail) = encoded.as_chunks::<4>();
    if !tail.is_empty() {
        return None;
    }
    for (i, &[a, b, c, d]) in words.iter().enumerate() {
        let (a, b) = (digit(a)?, digit(b)?);
        out.push(a << 2 | b >> 4);
        if c == b'=' && d == b'=' && i + 1 == words.len() {
            break;
        }
        let c = digit(c)?;
        out.push(b << 4 | c >> 2);
        if d == b'=' && i + 1 == words.len() {
            break;
        }
        out.push(c << 6 | digit(d)?);
    }
    Some(Cow::Owned(out))
}

fn fd_line(base: &Path, bytes: &[u8], style: Style) -> Option<Candidate> {
    let (text, absolute) = reported_path(base, bytes, style)?;
    let target = if text.ends_with('/') {
        Target::Dir(absolute)
    } else {
        Target::Location {
            file: FileRef::Path(absolute),
            at: LocPos::Byte(0),
            end: None,
        }
    };
    Some(Candidate::new(text).with_target(target))
}

/// Preserve the original jump target even when displaying a Unix name is lossy.
fn reported_path(base: &Path, bytes: &[u8], style: Style) -> Option<(Arc<str>, PathBuf)> {
    let decoded = String::from_utf8_lossy(bytes);
    let shown = shown_in(&decoded, style);
    let name = shown.trim_start_matches("./");
    if name.is_empty() {
        return None;
    }
    let path = if style == Style::Unix && matches!(decoded, Cow::Owned(_)) {
        Cow::Owned(ned_platform::remote::names::host_path_of_bytes(bytes))
    } else {
        Cow::Borrowed(Path::new(name))
    };
    let target = ned_platform::remote::names::join_reported(base, &path);
    Some((Arc::from(name), target))
}

impl OutputSink for Lines {
    fn batch(&mut self, batch: OutputBatch) {
        match batch.stream {
            OutputStream::Stderr => {
                let room = STDERR_KEPT.saturating_sub(self.errors.len());
                self.errors
                    .extend_from_slice(&batch.bytes[..room.min(batch.bytes.len())]);
            }
            OutputStream::Stdout | OutputStream::Pty => {
                let mut rest: &[u8] = &batch.bytes;
                while let Some(line) = next_record(&mut rest, &mut self.line, self.separator) {
                    self.take_line(&line);
                }
                self.flush();
            }
        }
    }

    fn exited(&mut self, info: &ExitInfo) {
        if !self.line.is_empty() && self.separator != 0 {
            let line = std::mem::take(&mut self.line);
            self.take_line(&line);
        }
        self.flush();
        if let Some(message) = failure(self.name, info, &self.errors, &self.req.cancel) {
            let logged = message.clone();
            self.core
                .apply("complete.external", move |cx| cx.editor().messages.push(logged));
            self.req.failed(&self.core, message);
        }
        self.sink.close();
    }
}

/// Exit 1 with no stderr message means rg found no matches.
fn failure(name: &str, info: &ExitInfo, errors: &[u8], cancel: &CancelToken) -> Option<String> {
    if cancel.is_cancelled() {
        return None;
    }
    // The programs name themselves (`rg: unrecognized flag -X`); the prompt's state names the program once.
    let first = String::from_utf8_lossy(errors)
        .lines()
        .find(|l| !l.trim().is_empty())
        .map(|l| {
            l.strip_prefix(name)
                .and_then(|rest| rest.strip_prefix(": "))
                .unwrap_or(l)
                .to_owned()
        });
    match info.status {
        ExitStatus::Code(0) => None,
        ExitStatus::Code(1) if first.is_none() => None,
        ExitStatus::NotStarted => {
            let option = if name == Kind::Rg.program() {
                RG_PROGRAM.name
            } else {
                FD_PROGRAM.name
            };
            Some(format!("{name}: the program could not start ({option})"))
        }
        _ => Some(format!(
            "{name}: {}",
            first.unwrap_or_else(|| "the program failed".to_owned())
        )),
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ned_base::CancelToken;
    use ned_search::walk::IgnoreMode;

    fn request(input: &str, options: &[&str]) -> SourceRequest {
        SourceRequest {
            all_files: true,
            failure: None,
            pending_files: None,
            picker: None,
            input: Arc::from(input),
            options: options.iter().map(|o| Arc::from(*o)).collect(),
            dir: PathBuf::from("/p"),
            paths: Arc::from([]),
            ignore: IgnoreMode::Standard,
            cancel: CancelToken::detached(),
        }
    }

    fn strings(args: &[OsString]) -> Vec<String> {
        args.iter().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn partial_ignore_overrides_need_the_program() {
        for kind in [Kind::Rg, Kind::Fd] {
            let tool = Tool::new(kind, &[PathBuf::from("/work")], &[], Syntax::Ned);
            for flag in ["--no-ignore-vcs", "--no-require-git"] {
                assert_eq!(tool.needed(&[Arc::from(flag)]), Ok(true), "{flag}");
            }
            assert_eq!(tool.needed(&[Arc::from("-I")]), Ok(false));
        }
    }

    #[test]
    fn a_symbol_search_uses_the_host_and_keeps_virtual_paths_across_reads() {
        let cancel = CancelToken::never();
        let root = Path::new("/ssh:host:/repo");
        let job = symbol_job(&Jobs::null(), root, "-set.name", &cancel);
        assert_eq!(job.cwd, root);
        let args = strings(&job.args);
        assert_eq!(
            &args[args.len() - 7..],
            [
                "--case-sensitive",
                "--fixed-strings",
                "--json",
                "-e",
                "-set.name",
                "--",
                "."
            ]
        );

        let info = ExitInfo {
            status: ExitStatus::Code(0),
            ..ExitInfo::NOT_STARTED
        };
        for (base, style, name) in [
            (root, Style::Unix, "./src/call.el"),
            (root, Style::Unix, "/repo/src/call.el"),
            (Path::new("/wsl:Debian:/repo"), Style::Windows, r".\src\call.el"),
        ] {
            let mut hits = Vec::new();
            let mut lines = SymbolLines::new(base, style, |hit| hits.push(hit));
            let record = hit(name, 3, "(-set.name t)\r\n", 1, 10);
            for part in record.chunks(7) {
                lines.push(OutputStream::Stdout, part, &cancel);
            }
            lines.push(OutputStream::Stdout, b"\n", &cancel);
            assert!(lines.failure(&info, &cancel).is_none());
            lines.push(OutputStream::Stdout, b"{", &cancel);
            assert!(lines.failure(&info, &cancel).is_some());
            assert_eq!(hits.len(), 1);
            assert_eq!(&*hits[0].path, base.join("src/call.el"));
            assert_eq!(hits[0].line_number, 3);
            assert_eq!(hits[0].line, b"(-set.name t)");
        }
    }

    #[test]
    fn fds_command_line_is_written_for_the_shell_that_runs_it() {
        assert_eq!(fd_program("  "), "fd");
        assert_eq!(fd_program(" /opt/my fd "), "/opt/my fd");
        let base = "--color=never --hidden --prune --exclude .git --print0 --type file";
        let flags = [Arc::from("-g"), Arc::from("*.rs")];
        let table = [
            (ShellKind::Posix, "fd", format!("fd {base} -g '*.rs'")),
            (ShellKind::Posix, "~/my tools/fd", format!("~/'my tools/fd' {base} -g '*.rs'")),
            (ShellKind::Fish, "/opt/fd", format!("/opt/fd {base} -g '*.rs'")),
            (ShellKind::Pwsh, r"C:\my tools\fd.exe", format!("& 'C:\\my tools\\fd.exe' {base} -g '*.rs'")),
            (
                ShellKind::Cmd,
                r"C:\my tools\fd.exe",
                r#""C:\my tools\fd.exe" "--color=never" --hidden --prune --exclude .git --print0 --type file -g "*.rs""#
                    .to_owned(),
            ),
        ];
        for (kind, program, line) in table {
            assert_eq!(fd_command(kind, program, &flags, Style::Unix), line, "{kind:?}");
            assert!(fd_lists_with_nul(&line), "{kind:?}: {line}");
        }
        assert!(!fd_lists_with_nul("xargs -0 echo"));
        assert!(!fd_lists_with_nul("fd -0 | xargs -0 echo"));
        assert!(!fd_lists_with_nul("fd -d10"));
        let flags = [Arc::from("-H0")];
        let line = fd_command(ShellKind::Posix, "my-finder", &flags, Style::Unix);
        assert!(!line.contains("--print0"));
        assert!(fd_lists_with_nul(&line));
    }

    #[test]
    fn a_directory_named_like_an_option_is_searched_as_a_directory() {
        let dirs = [PathBuf::from("/p/--pre=tools/run"), PathBuf::from("/p/src")];
        let request = request("foo", &["-C", "2"]);
        let rg = Tool::new(Kind::Rg, &dirs, &[], Syntax::Ned);
        let args = strings(&rg.args(&request, Style::Unix).expect("args"));
        let paths = ["-e", "foo", "--", "--pre=tools/run", "src"];
        assert!(args.ends_with(&paths.map(str::to_owned)), "{args:?}");
        let fd = Tool::new(Kind::Fd, &dirs, &[], Syntax::Ned);
        let args = strings(&fd.args(&request, Style::Unix).expect("args"));
        assert!(
            args.contains(&"--search-path=--pre=tools/run".to_owned()),
            "{args:?}"
        );
        let dirs = [PathBuf::from("/p/-"), PathBuf::from("/p/src")];
        let rg = Tool::new(Kind::Rg, &dirs, &[], Syntax::Ned);
        let args = strings(&rg.args(&request, Style::Unix).expect("args"));
        assert!(
            args.ends_with(&["--", "./-", "src"].map(str::to_owned)),
            "{args:?}"
        );
        let (name, path) = reported_path(Path::new("/p/"), b"./-/a.txt", Style::Unix).expect("a path");
        assert_eq!((&*name, path), ("-/a.txt", PathBuf::from("/p/-/a.txt")));
    }

    #[test]
    fn rg_lists_paths_or_counts_under_its_flags() {
        let opts = |o: &[&str]| o.iter().map(|o| Arc::from(*o)).collect::<Vec<Arc<str>>>();
        let output = |o: &[&str]| rg_output(&session::split_flags(&opts(o), rg::MAPPED, rg::VALUED));
        assert_eq!(output(&["-w", "-l"]), RgOutput::Files);
        assert_eq!(output(&["-il"]), RgOutput::Files);
        assert_eq!(output(&["-itlua", "-C", "2"]), RgOutput::Json);
        assert_eq!(output(&["-g", "-l"]), RgOutput::Json);
        assert_eq!(output(&["-g", "-c"]), RgOutput::Json);
        assert_eq!(output(&["-g*.c"]), RgOutput::Json);
        assert_eq!(output(&["-r", "-l"]), RgOutput::Json);
        assert_eq!(output(&["-wrc"]), RgOutput::Json);
        assert_eq!(output(&["-ic"]), RgOutput::Counts);
        assert_eq!(output(&["--count-matches"]), RgOutput::Counts);
        let sep = record_separator(&Parser::Paths(PathBuf::new()));
        assert_eq!(sep, 0);
        assert_eq!(record(b"a\r", sep), b"a\r");
        assert_eq!(record(b"a\r", b'\n'), b"a");
        assert_eq!(output(&["--files-without-match"]), RgOutput::Files);
        assert_eq!(output(&["-w", "-C", "2", "--line-regexp"]), RgOutput::Json);
        let count = count_line(Path::new("/p"), b"./a/x.lua", b"3", Style::Unix).expect("a count");
        assert_eq!(&*count.text, "a/x.lua:3");
        assert!(matches!(
            &count.target,
            Some(Target::Location { file: FileRef::Path(path), .. }) if path == Path::new("/p/a/x.lua")
        ));
    }

    fn hit(path: &str, line: u32, text: &str, start: usize, end: usize) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "type": "match", "data": {
                "path": {"text": path}, "lines": {"text": text}, "line_number": line,
                "submatches": [{"start": start, "end": end}]
            }
        }))
        .expect("JSON")
    }

    #[test]
    fn external_searches_keep_a_line_break_in_one_file_name() {
        let dirs = [PathBuf::from("/p")];
        let rg = Tool::rg(&dirs, &[], Syntax::Ned);
        let fd = Tool::fd(&dirs, &[], Syntax::Ned);
        // On Windows one letter before the colon would be a drive.
        let name = "./xy: binary file matches (found z)\nother.txt";
        let hit = serde_json::json!({
            "type": "match", "data": {
                "path": {"text": name}, "lines": {"text": "hit\n"}, "line_number": 1,
                "submatches": [{"start": 0, "end": 3}]
            }
        });
        let mut h = ned_app::headless::Harness::new(Default::default()).expect("editor");
        for (tool, flags, format, output) in [
            (&rg, &["-w", "-g", "!other.txt"][..], "--json", format!("{hit}\n")),
            (&rg, &["--no-json", "-C", "2"], "--json", format!("{hit}\n")),
            (&rg, &["-ic"], "--null", format!("{name}\x001\n")),
            (&rg, &["-w", "-l"], "--null", format!("{name}\x00")),
            (&fd, &["--changed-within", "1d"], "--print0", format!("{name}\0")),
            (&fd, &["--print0"], "--print0", format!("{name}\0")),
            (&fd, &["-0"], "-0", format!("{name}\0")),
        ] {
            for size in [1, 2, 7, 64, output.len()] {
                let req = request("hit", flags);
                let args = strings(&tool.args(&req, Style::Unix).expect("args"));
                assert_eq!(args.iter().filter(|arg| *arg == format).count(), 1, "{args:?}");
                if format == "-0" {
                    assert!(!args.iter().any(|arg| arg == "--print0"));
                }
                let (mut lines, mut rows) = h.update(|cx| {
                    let (sink, rows) = crate::source::collect::start(cx, "test", false);
                    (
                        tool.lines(req, Style::Unix, sink, cx.services().core.clone()),
                        rows,
                    )
                });
                for bytes in output.as_bytes().chunks(size) {
                    lines.batch(OutputBatch {
                        stream: OutputStream::Stdout,
                        bytes: bytes.to_vec().into(),
                    });
                }
                lines.exited(&ExitInfo {
                    status: ExitStatus::Code(0),
                    ..ExitInfo::NOT_STARTED
                });
                h.settle();
                let rows = rows.try_recv().expect("the search ended");
                assert_eq!(rows.len(), 1, "{flags:?}, {size} bytes at a time");
                let Some(Target::Location {
                    file: FileRef::Path(path),
                    ..
                }) = &rows[0].target
                else {
                    panic!("missing path")
                };
                assert_eq!(path, &Path::new("/p").join(name));
                assert!(rows[0].text.starts_with(&name[2..]));
            }
        }
    }

    #[test]
    fn fd_lines_are_files_and_directories() {
        let base = Path::new("/p");
        let file = fd_line(base, b"./a/x.lua", Style::Unix).expect("a file");
        assert_eq!(&*file.text, "a/x.lua");
        let dir = fd_line(base, b"a/sub/", Style::Unix).expect("a directory");
        assert!(matches!(&dir.target, Some(Target::Dir(path)) if path == Path::new("/p/a/sub")));
        let unix = fd_line(base, br"sub/a\b", Style::Unix).expect("a literal backslash");
        assert_eq!(&*unix.text, r"sub/a\b");
        let windows = fd_line(base, br".\a b\sub\", Style::Windows).expect("a Windows directory");
        assert_eq!(&*windows.text, "a b/sub/");
        assert!(matches!(windows.target, Some(Target::Dir(_))));
    }

    #[test]
    fn a_unix_name_that_looks_like_a_drive_stays_on_its_host() {
        let base = Path::new("/ssh:host:/repo/");
        for name in ["x:notes", "./x:notes", "C:/notes"] {
            let row = fd_line(base, name.as_bytes(), Style::Unix).expect("a file");
            let expected = format!("/ssh:host:/repo/{}", name.trim_start_matches("./"));
            assert!(matches!(
                row.target, Some(Target::Location { file: FileRef::Path(path), .. })
                    if path.as_os_str() == expected.as_str()
            ));
        }
    }

    #[test]
    fn windows_searches_request_slashes_after_the_users_flags() {
        let req = request("needle", &["--path-separator", "!"]);
        for kind in [Kind::Rg, Kind::Fd] {
            let tool = Tool::new(kind, &[PathBuf::from("C:/work")], &[], Syntax::Ned);
            let args = strings(&tool.args(&req, Style::Windows).expect("args"));
            assert!(args.windows(2).any(|pair| pair == ["!", "--path-separator=/"]));
        }
        let command = fd_command(ShellKind::Cmd, "fd", &[], Style::Windows);
        assert!(command.ends_with(r#""--path-separator=/""#), "{command}");
    }

    #[test]
    fn rg_json_uses_the_reported_match_bytes_and_normalizes_only_the_path() {
        let mut rg = RgLines {
            base: PathBuf::new(),
            highlight: None,
            max_columns: None,
            file: None,
        };
        let message = serde_json::json!({
            "type": "match", "data": {
                "path": { "text": r"\\?\UNC\server\share\needle file.c" },
                "lines": { "text": "é\\needle\r\n" },
                "line_number": 7, "submatches": [{"start": 3, "end": 9}]
            }
        });
        let c = rg
            .json_line(message.to_string().as_bytes(), Style::Windows)
            .expect("JSON match");
        assert_eq!(c.group.as_deref(), Some("//server/share/needle file.c"));
        assert_eq!(crate::presenter::render::row_text(&c, true), "7:é\\needle");
        let [span] = &c.highlights[..] else {
            panic!("one match")
        };
        assert_eq!(&c.text[span.start as usize..span.end as usize], "needle");
        assert!(matches!(c.target, Some(Target::Location {
            file: FileRef::Path(file), at: LocPos::LineCol { line: 7, col: 3, .. },
            end: Some(LocPos::LineCol { line: 7, col: 9, .. }),
        }) if file.as_os_str() == "//server/share/needle file.c"));
        for (s, bytes) in [
            ("/w==", &[255][..]),
            ("/+4=", &[255, 238]),
            ("/+7d", &[255, 238, 221]),
        ] {
            assert_eq!(
                json_bytes(&serde_json::json!({"bytes": s})).as_deref(),
                Some(bytes)
            );
        }
    }
}
