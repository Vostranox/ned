// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Search the system file index and stream absolute paths to the picker.

mod backend;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant, SystemTime};

use futures_util::future::LocalBoxFuture;
use ned_base::Prio;
use ned_base::thread::{Role, spawn_named};
use ned_core::command::{Args, CmdResult, Invocation};
use ned_core::files::{SizeFlavor, human_readable};
use ned_core::list::index::{FileRef, LocPos, Target};
use ned_core::option::opt;
use ned_core::prompt::Asker;
use ned_core::prompt::annotation::Field;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::CoreSender;
use ned_core::{AsyncCx, CmdError, Cx};
use ned_proc::{ChildContext, ExitStatus};
use ned_search::regex::Syntax;

use self::backend::{Backend, EVERYTHING_RESULTS, PathFilter};
use super::{Where, buffer_dir, command, fd, given_dirs, pick_in, scope, search_label};
use crate::input;
use crate::session::{self, PickerContext, PickerDef, SearchReport, SessionSpec, SortOrder};
use crate::source::builtin::{Clock, age};
use crate::source::process::{Line, LineParser, ProcessCommand, RunEnd, spawn_lines};
use crate::source::{Candidate, CandidateSink, Category, Source, SourceRequest};

pub const NAME: &str = "locate";

const HISTORY: &str = "locate";

const STAT_ROWS: usize = 200;

const STAT_TIME: Duration = Duration::from_millis(250);

ned_core::declare_options! {
    /// Choose the program that `\[file.locate]` uses to search the system's file index.
    /// Enter a path (`~` means home) or a name on `PATH`, including `env.path_prepend`.
    /// Leave it empty to use the system default.
    ///
    /// - Windows uses `es` with Everything's search syntax. Everything must be running.
    /// - macOS uses `mdfind` to search names with Spotlight.
    /// - Other systems try `plocate`, then `locate`.
    ///
    /// The executable name determines the search syntax. Programs other than `es` and `mdfind`
    /// receive `locate -i --regex` arguments. Changes apply to new searches.
    pub PROGRAM: Arc<str> = "locate.program", default Arc::from(""), scopes GLOBAL,
        example Arc::from("C:/Program Files/Everything/es.exe");
    /// Arguments `file.locate` gives `locate.program` before the words, as if typed first after ` -`:
    /// Everything's `-sort-date-modified`, `-instance 1.5a` or `-path C:/work`, locate's `-b`. A change
    /// applies to the searches started from then on.
    pub ARGUMENTS: Vec<Arc<str>> = "locate.arguments", default Vec::new(), scopes GLOBAL,
        example vec![Arc::from("-sort-date-modified")];
}

/// If no program is found, let the first one report the launch error.
#[expect(clippy::disallowed_methods, reason = "called on the I/O pool")]
fn find_system(path: Option<&OsStr>, cwd: &Path) -> OsString {
    let programs = ned_platform::file_index_programs();
    programs
        .iter()
        .find(|program| ned_proc::find_program(OsStr::new(program), path, cwd).is_ok())
        .or(programs.first())
        .map_or_else(|| OsString::from(NAME), OsString::from)
}

fn build(cx: &mut Cx<'_>, ctx: &PickerContext) -> Result<SessionSpec, CmdError> {
    let Where { dir, .. } = scope(cx.editor(), ctx, NAME);
    let dirs = given_dirs(cx.editor(), ctx, NAME).unwrap_or_default();
    let ed = cx.editor();
    let option = opt(ed, PROGRAM, ctx.buffer, ctx.view);
    let program = std::cell::OnceCell::new();
    if !option.trim().is_empty() {
        let _ = program.set(OsString::from(option.trim()));
    }
    let label = if dirs.is_empty() {
        "Locate: ".to_owned()
    } else {
        search_label(ed, "Locate", &dirs)
    };
    let source = LocateSource {
        program: Rc::new(program),
        arguments: opt(ed, ARGUMENTS, ctx.buffer, ctx.view),
        scope: dirs.clone(),
        syntax: input::regex_syntax(ed),
        cwd: dir.clone(),
    };
    Ok(SessionSpec {
        file_locations: true,
        dir: Some(dir),
        place: (dirs.len() > 1).then_some(session::SearchPlace::Dirs(dirs)),
        sort: SortOrder::Store,
        history: Some(Arc::from(HISTORY)),
        require_match: true,
        keymap: Some(Arc::from(super::prompt::SEARCH_MAP)),
        file_details: true,
        ..SessionSpec::new(label, Rc::new(source))
    })
}

#[derive(Clone)]
struct LocateSource {
    program: Rc<std::cell::OnceCell<OsString>>,
    arguments: Vec<Arc<str>>,
    /// An empty scope covers the whole index.
    scope: Vec<PathBuf>,
    syntax: Syntax,
    cwd: PathBuf,
}

impl Source for LocateSource {
    fn name(&self) -> &str {
        NAME
    }

    fn category(&self) -> Category {
        Category::File
    }

    fn is_async(&self) -> bool {
        true
    }

    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        if let Some(program) = self.program.get() {
            self.search(cx, req, sink, program);
            return Ok(());
        }
        // Defer discovery until the prompt owns the keys.
        let source = self.clone();
        let dir = self.cwd.clone();
        let services = cx.services();
        let path =
            ned_proc::env::var(&services.env.build(ChildContext::Job, &[]), "PATH").map(OsStr::to_owned);
        let job = services.cpu.run(Prio::Io, req.cancel.clone(), move |_| {
            find_system(path.as_deref(), &dir)
        });
        cx.spawn(
            ned_core::runtime::task::TaskScope::Detached,
            "locate.program",
            move |core| {
                Box::pin(async move {
                    if let Ok(program) = job.await
                        && !req.cancel.is_cancelled()
                    {
                        let program = source.program.get_or_init(|| program);
                        let _ = core.update(|cx| source.search(cx, req, sink, program));
                    } else {
                        sink.close();
                    }
                })
            },
        );
        Ok(())
    }
}

impl LocateSource {
    fn search(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink, program: &OsStr) {
        let backend = Backend::of(program);
        let core = cx.services().core.clone();
        let words: Vec<&str> = input::words(&req.input).collect();
        let arguments: Vec<Arc<str>> = self.arguments.iter().chain(req.options.iter()).cloned().collect();
        let cap = (backend == Backend::Everything && !req.all_files).then_some(EVERYTHING_RESULTS);
        let search = match backend::search(backend, &words, self.syntax, &self.scope, &arguments, cap) {
            Ok(Some(search)) => search,
            Ok(None) => {
                sink.close();
                return;
            }
            Err(message) => {
                req.failed(&core, message);
                sink.close();
                return;
            }
        };
        let name = Path::new(program)
            .file_stem()
            .map_or_else(|| NAME.to_owned(), |stem| stem.to_string_lossy().into_owned());
        let command = ProcessCommand {
            program: program.to_owned(),
            args: search.args,
            cwd: self.cwd.clone(),
        };
        let rows = Rows {
            filter: search.filter,
            cap,
            rows: 0,
            core,
            details: Details::default(),
        };
        let (job, separator) = backend.job(command, &req.cancel);
        spawn_lines(cx, name, job, separator, req, sink, Box::new(rows));
    }
}

struct Meta {
    is_dir: bool,
    len: u64,
    modified: Option<SystemTime>,
}

/// All rows share one timeout. A stat on an offline drive can hang, so abandon
/// further metadata lookups once the budget runs out.
#[derive(Default)]
struct Details {
    worker: Option<(Sender<PathBuf>, Receiver<Option<Meta>>)>,
    looked: usize,
    spent: Duration,
    over: bool,
    /// Created on the first successful stat so the local time zone is read off the core.
    clock: Option<Clock>,
}

impl Details {
    #[expect(
        clippy::disallowed_methods,
        reason = "waits on the job's I/O thread, for the first rows of a search, within its time"
    )]
    fn of(&mut self, path: &Path) -> Option<(Arc<[Field]>, bool)> {
        if self.over || self.looked >= STAT_ROWS {
            return None;
        }
        let left = STAT_TIME.saturating_sub(self.spent);
        if self.worker.is_none() {
            self.worker = stat_thread();
        }
        let Some((ask, answers)) = &self.worker else {
            self.over = true;
            return None;
        };
        let start = Instant::now();
        let answer = ask
            .send(path.to_path_buf())
            .ok()
            .and_then(|()| answers.recv_timeout(left).ok());
        self.looked += 1;
        self.spent += start.elapsed();
        let Some(answer) = answer else {
            self.over = true;
            return None;
        };
        let meta = answer?;
        let clock = *self.clock.get_or_insert_with(Clock::now);
        let size = if meta.is_dir {
            String::new()
        } else {
            human_readable(meta.len, SizeFlavor::Plain, "")
        };
        let fields = [
            Field::value(format!("{size:>7}"), 7),
            Field::value(format!("{:>12}", age(meta.modified, clock)), 12),
        ];
        Some((Arc::from(fields), meta.is_dir))
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "the thread's own blocking loop: stats of the paths a search printed"
)]
fn stat_thread() -> Option<(Sender<PathBuf>, Receiver<Option<Meta>>)> {
    let (ask, asked) = mpsc::channel::<PathBuf>();
    let (answer, answers) = mpsc::channel();
    spawn_named("ned-locate-stat".to_owned(), Role::Io, move || {
        for path in asked.iter() {
            let meta = std::fs::metadata(&path).ok().map(|meta| Meta {
                is_dir: meta.is_dir(),
                len: meta.len(),
                modified: meta.modified().ok(),
            });
            if answer.send(meta).is_err() {
                return;
            }
        }
    })
    .ok()?;
    Some((ask, answers))
}

struct Rows {
    filter: PathFilter,
    cap: Option<usize>,
    rows: usize,
    core: CoreSender,
    details: Details,
}

impl LineParser for Rows {
    fn line(&mut self, text: &str, req: &SourceRequest) -> Line {
        if text.trim().is_empty() {
            return Line::Skip;
        }
        let path = Path::new(text);
        if !path.is_absolute() {
            return Line::Other;
        }
        let shown = ned_platform::path::shown(path);
        if !self.filter.admits(&shown) {
            return Line::Skip;
        }
        if let Some(cap) = self.cap
            && self.rows >= cap
        {
            if self.rows == cap {
                session::report(&self.core, &req.cancel, SearchReport::Cut);
            }
            self.rows += 1;
            return Line::Skip;
        }
        self.rows += 1;
        let details = self.details.of(path);
        let is_dir = details.as_ref().is_some_and(|(_, is_dir)| *is_dir);
        let target = if is_dir {
            Target::Dir(path.to_path_buf())
        } else {
            Target::Location {
                file: FileRef::Path(path.to_path_buf()),
                at: LocPos::Byte(0),
                end: None,
            }
        };
        let row = Candidate::new(&*shown).with_target(target);
        Line::Row(match details {
            Some((fields, _)) => row.with_fields(fields),
            None => row,
        })
    }

    fn ended(&mut self, end: &RunEnd<'_>, core: &CoreSender, req: &SourceRequest) {
        if let Some(message) = failure(end) {
            let logged = message.clone();
            core.apply("complete.locate", move |cx| cx.editor().messages.push(logged));
            session::report(core, &req.cancel, SearchReport::Failed(message));
        }
    }
}

/// Silent exit 1 means no matches. Check non-path stdout for errors too,
/// since `es` reports a missing Everything instance there.
fn failure(end: &RunEnd<'_>) -> Option<String> {
    let name = end.name;
    let first = |bytes: &[u8]| {
        String::from_utf8_lossy(bytes)
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(|line| {
                line.strip_prefix(name)
                    .and_then(|rest| rest.strip_prefix(": "))
                    .unwrap_or(line)
                    .to_owned()
            })
    };
    let said = first(end.errors).or_else(|| first(end.other));
    match end.status {
        ExitStatus::Code(0) => None,
        ExitStatus::Code(1) if said.is_none() => None,
        ExitStatus::NotStarted => Some(format!("{name}: the program could not start ({})", PROGRAM.name)),
        _ => Some(format!(
            "{name}: {}",
            said.unwrap_or_else(|| "the program failed".to_owned())
        )),
    }
}

fn locate(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let cwd = buffer_dir(&core, &inv)?;
        let at = Where {
            dir: cwd.clone(),
            wide: false,
        };
        let choice = pick_in(&core, Asker::of(&inv), NAME, at).await?;
        fd::visit_choice(&core, &inv, choice, &cwd).await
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
        "file.locate",
        "Visit a file found in the system's index of file names (Everything, Spotlight or locate).\nUse `PATH:N` for line N, `PATH:N:C` for column C, or `PATH:N-M` to select whole lines.",
        locate,
    )
}
