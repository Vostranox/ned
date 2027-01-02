// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! `project.find_file` lists project files as project.el does.
//! Wide mode bypasses Git to include ignored files.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{CancelToken, Kinded, Prio, ViewId};
use ned_core::command::args::cancellable;
use ned_core::command::{Args, CmdResult, Invocation, Prefix, look_up};
use ned_core::list::index::{FileRef, LocPos, Target};
use ned_core::prompt::history::HistoryView;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::TaskScope;
use ned_core::{AsyncCx, CmdError, Cx, Editor};
use ned_git::cli::Invocation as GitInvocation;
use ned_git::gix_reads::gitmodules_paths;
use ned_git::{GitConfig, GitDeps, GitError, GitService};
use ned_platform::dirs::Dirs;
use ned_platform::remote::names::{host_path_of_bytes, join_reported};
use ned_search::walk::{EntryKind, IgnoreMode};
use ned_store::HistoryValue;

use super::{
    CHUNK, Where, abbreviate, abbreviate_dir, buffer_dir, chosen_scope, command, pick_in, project_or, visit,
};
use crate::session::{self, Choice, PickerContext, PickerDef, SessionSpec};
use crate::source::{Candidate, CandidateBatch, CandidateSink, Category, Source, SourceRequest};

pub const NAME: &str = "files";

/// With `--sparse` (Git 2.35+), `listed_names` can skip sparse directories by their trailing slash.
const LS_FILES: [&str; 7] = [
    "ls-files",
    "-z",
    "-c",
    "--exclude-standard",
    "--sparse",
    "-o",
    "--deduplicate",
];

/// Pickers, git buffers and checkpoints must share one actor per worktree.
pub fn git_service(cx: &mut Cx<'_>) -> GitService {
    if let Some(service) = cx.editor().ext.get::<GitService>() {
        return service.clone();
    }
    let trust = crate::git_trust::decisions(cx);
    let services = cx.services();
    let deps = GitDeps {
        rt: services.rt.clone(),
        cpu: services.cpu.clone(),
        jobs: services.jobs.clone(),
        watch: services.watch.clone(),
        clock: Arc::clone(&services.clock),
        trust,
    };
    let cache_dir = cx.editor().ext.get::<Dirs>().map(|dirs| dirs.cache().join("git"));
    let service = GitService::new(
        deps,
        GitConfig {
            cache_dir,
            ..GitConfig::default()
        },
    );
    cx.editor().ext.insert(service.clone());
    service
}

pub fn git_error(err: GitError) -> CmdError {
    match err {
        GitError::Cancelled | GitError::Stopped { .. } => CmdError::Cancelled,
        GitError::NotARepository(_)
        | GitError::TooOld { .. }
        | GitError::Patch(_)
        | GitError::Busy { .. }
        | GitError::Untrusted { .. }
        | GitError::Io {
            kind: ned_base::ErrorKind::NotFound,
            ..
        } => CmdError::user(err.to_string()),
        other => CmdError::failed(other.kind(), &other),
    }
}

pub async fn project_files(
    core: &AsyncCx,
    root: &Path,
    wide: bool,
    cancel: &CancelToken,
) -> Result<Vec<PathBuf>, CmdError> {
    if wide {
        return walk(core, root, IgnoreMode::None, cancel).await;
    }
    let vfs = Arc::clone(&core.services().vfs);
    if ned_platform::fs::if_present(vfs.stat(&root.join(".git")).await)
        .map_err(|err| CmdError::user(format!("{}: {err}", root.display())))?
        .is_some()
    {
        return git_files(
            core,
            root.to_path_buf(),
            String::new(),
            cancel.clone(),
            Vec::new(),
        )
        .await;
    }
    walk(core, root, IgnoreMode::Standard, cancel).await
}

fn git_files(
    core: &AsyncCx,
    root: PathBuf,
    prefix: String,
    cancel: CancelToken,
    mut ancestors: Vec<PathBuf>,
) -> LocalBoxFuture<'_, Result<Vec<PathBuf>, CmdError>> {
    Box::pin(async move {
        let service = core.update(git_service)?;
        let repo = service
            .open_cancellable(&root, &cancel)
            .await
            .map_err(git_error)?;
        let worktree = &repo.paths().worktree;
        if ancestors.contains(worktree) {
            return Ok(Vec::new());
        }
        ancestors.push(worktree.clone());
        let out = repo
            .run(GitInvocation::read(LS_FILES), cancel.clone())
            .await
            .and_then(|out| out.checked("git ls-files"))
            .map_err(git_error)?;
        if out.truncated {
            return Err(CmdError::user("git ls-files returned an incomplete listing"));
        }
        let modules = submodules(core, &root).await?;
        let (stdout, skipped, named) = (out.stdout, modules.clone(), prefix.clone());
        let mut files = core
            .services()
            .cpu
            .run(Prio::Interactive, cancel.clone(), move |_| {
                listed_names(&stdout, &skipped, &named)
            })
            .await?;
        let vfs = Arc::clone(&core.services().vfs);
        for module in &modules {
            let dir = root.join(module);
            // In an uninitialized submodule, git would list the superproject.
            if ned_platform::fs::if_present(vfs.stat(&dir.join(".git")).await)
                .map_err(|err| CmdError::user(format!("{}: {err}", dir.display())))?
                .is_none()
            {
                continue;
            }
            let inner = git_files(
                core,
                dir,
                format!("{prefix}{module}/"),
                cancel.clone(),
                ancestors.clone(),
            )
            .await?;
            files.extend(inner);
        }
        Ok(files)
    })
}

/// Both Git and fd separate names with NUL. Submodules contribute their own listings.
fn listed_names(stdout: &[u8], modules: &[String], prefix: &str) -> Vec<PathBuf> {
    stdout
        .split(|b| *b == 0)
        .filter(|name| !name.is_empty() && !name.ends_with(b"/"))
        .map(|name| name.strip_prefix(b"./").unwrap_or(name))
        .filter(|name| !modules.iter().any(|module| module.as_bytes() == *name))
        .map(|name| {
            let path = host_path_of_bytes(name);
            if prefix.is_empty() {
                path
            } else {
                let mut name = std::ffi::OsString::from(prefix);
                name.push(path);
                PathBuf::from(name)
            }
        })
        .collect()
}

async fn submodules(core: &AsyncCx, root: &Path) -> Result<Vec<String>, CmdError> {
    let path = root.join(".gitmodules");
    let Some(bytes) = ned_platform::fs::if_present(core.services().vfs.read(&path).await)
        .map_err(|err| CmdError::user(format!("{}: {err}", path.display())))?
    else {
        return Ok(Vec::new());
    };
    Ok(gitmodules_paths(&String::from_utf8_lossy(&bytes)))
}

async fn walk(
    core: &AsyncCx,
    root: &Path,
    mode: IgnoreMode,
    cancel: &CancelToken,
) -> Result<Vec<PathBuf>, CmdError> {
    if ned_platform::fs::ssh::is_remote(root) {
        let jobs = &core.services().jobs;
        let spec = super::external::file_listing(jobs, root, mode == IgnoreMode::None, cancel);
        let out = jobs.run(spec).await.map_err(|err| match err {
            ned_proc::JobError::Cancelled => CmdError::Cancelled,
            _ => CmdError::failed(err.kind(), &err),
        })?;
        if !out.exit.success() {
            let reason = String::from_utf8_lossy(&out.stderr);
            return Err(CmdError::user(format!(
                "fd in {}: {}",
                root.display(),
                reason.trim()
            )));
        }
        if out.truncated {
            return Err(CmdError::user("fd returned an incomplete listing"));
        }
        return Ok(core
            .services()
            .cpu
            .run(Prio::Interactive, cancel.clone(), move |_| {
                listed_names(&out.stdout, &[], "")
            })
            .await?);
    }
    let cache = core.update(super::fd::listings)?;
    let budget = core.services().cpu.budget();
    let walked = root.to_path_buf();
    let (files, skipped) = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |token| {
            // Held for the walk only, since the paths are copied out: a cancelled walk then leaves no
            // watches behind, and a finished one keeps its listing with its watches hidden.
            let _lease = cache.lease(&walked, mode);
            let listing = cache
                .get(&walked, mode, Some(&budget), token)
                .map_err(|err| CmdError::user(err.to_string()))?;
            let files: Vec<PathBuf> = (0..listing.len())
                .filter(|&i| listing.kind(i) != EntryKind::Dir)
                .map(|i| PathBuf::from(listing.path(i)))
                .collect();
            Ok::<_, CmdError>((files, listing.skipped().clone()))
        })
        .await??;
    core.update(|cx| super::fd::notice_skipped(cx, &skipped))?;
    Ok(files)
}

/// For a single file the shared path includes its name.
fn common_parent(files: &[PathBuf]) -> PathBuf {
    let mut parent = super::common_dir(files);
    // A host's name that looks like a drive has no local root to strip.
    if parent.has_root() || matches!(parent.components().next(), Some(std::path::Component::Prefix(_))) {
        return PathBuf::new();
    }
    if files.first() == Some(&parent) {
        parent.pop();
    }
    parent
}

/// Files are relative to the project root. The prompt directory already includes `parent`.
struct Names {
    files: Vec<PathBuf>,
    parent: PathBuf,
}

struct Prepared {
    view: ViewId,
    dir: PathBuf,
    names: Arc<Names>,
}

#[derive(Default)]
struct Listings(Vec<Prepared>);

fn take_prepared(ed: &mut Editor, view: ViewId, dir: &Path) -> Option<Arc<Names>> {
    let listings = &mut ed.ext.get_mut::<Listings>()?.0;
    let at = listings.iter().position(|p| p.view == view && p.dir == dir)?;
    Some(listings.remove(at).names)
}

fn candidate(dir: &Path, name: &Path) -> Candidate {
    Candidate::new(ned_platform::path::shown(name).as_ref()).with_target(Target::Location {
        file: FileRef::Path(join_reported(dir, name)),
        at: LocPos::Byte(0),
        end: None,
    })
}

fn stream(names: &Names, dir: &Path, sink: &CandidateSink, cancel: &CancelToken) {
    for chunk in names.files.chunks(CHUNK) {
        if cancel.is_cancelled() {
            return;
        }
        let batch = chunk
            .iter()
            .map(|file| candidate(dir, file.strip_prefix(&names.parent).unwrap_or(file)))
            .collect();
        // A closed sink means the picker has moved on.
        if sink.push_blocking(CandidateBatch(batch)).is_err() {
            return;
        }
    }
}

fn spec(dir: PathBuf, source: Rc<dyn Source>, future: Vec<Arc<str>>) -> SessionSpec {
    let abbreviated = abbreviate_dir(&dir);
    let label = format!("Find file in {abbreviated}: ");
    // History can spell the same directory with or without `~`. Both prefixes need a trailing slash.
    let prefixes = [abbreviated, ned_platform::path::shown_dir(&dir)];
    SessionSpec {
        file_locations: true,
        dir: Some(dir),
        history: Some(Arc::from(ned_core::prompt::history::FILES)),
        history_view: Some(HistoryView(Rc::new(move |all| below(&prefixes, all)))),
        history_adds: false,
        future,
        ..SessionSpec::new(label, source)
    }
}

fn below(prefixes: &[String], all: &[HistoryValue]) -> Vec<Arc<str>> {
    let mut seen: HashSet<&str> = HashSet::new();
    all.iter()
        .filter_map(|entry| {
            let rest = prefixes
                .iter()
                .find_map(|prefix| entry.value.strip_prefix(prefix.as_str()))?;
            (!rest.is_empty() && seen.insert(rest)).then(|| Arc::from(rest))
        })
        .collect()
}

fn name_char(c: char) -> bool {
    c.is_alphanumeric() || "-@~/_.${}#%,:".contains(c) || ned_platform::path::Style::HOST.is_separator(c)
}

/// Bound the scan on either side of point even on a single line of minified JSON.
const AROUND: usize = 1024;

fn name_in(line: &str, col: usize) -> Option<&str> {
    let col = col.min(line.len());
    let start = line[..col]
        .char_indices()
        .rev()
        .take_while(|(_, c)| name_char(*c))
        .last()
        .map_or(col, |(i, _)| i);
    let end = line[col..]
        .find(|c: char| !name_char(c))
        .map_or(line.len(), |n| col + n);
    let name = line[start..end].trim_end_matches(['.', ',', ':', ';']);
    name.chars().any(char::is_alphanumeric).then_some(name)
}

fn relative_to(dir: &Path, name: &str) -> Arc<str> {
    let name = ned_platform::path::shown_in(name, ned_platform::path::Style::HOST);
    let path = Path::new(name.as_ref());
    ned_platform::path::expand_tilde(path)
        .strip_prefix(dir)
        .ok()
        .map(ned_platform::path::shown)
        .filter(|rest| !rest.is_empty())
        .map_or_else(|| Arc::from(name.as_ref()), |rest| Arc::from(rest.as_ref()))
}

fn future_of(ed: &Editor, view: ViewId, dir: &Path) -> Vec<Arc<str>> {
    let mut future: Vec<Arc<str>> = name_at_point(ed, view, dir).into_iter().collect();
    let file = ed
        .views
        .get(view)
        .and_then(|v| ed.buffers.get(v.buffer))
        .and_then(|b| b.file.as_ref())
        .map(|f| relative_to(dir, &ned_platform::path::shown(&f.path)));
    if let Some(file) = file.filter(|file| !future.contains(file)) {
        future.push(file);
    }
    future
}

fn name_at_point(ed: &Editor, view: ViewId, dir: &Path) -> Option<Arc<str>> {
    let v = ed.views.get(view)?;
    let text = ed.buffers.get(v.buffer)?.text();
    let pos = text.floor_char_boundary(v.sels.primary().head.min(text.len()));
    let range = text.line_range(text.line_of(pos));
    let start = text.floor_char_boundary(pos.saturating_sub(AROUND).max(range.start));
    let end = text.floor_char_boundary((pos + AROUND).min(range.end));
    let line = text.slice(start..end).to_cow();
    let line = line.trim_end_matches(['\n', '\r']);
    name_in(line, pos - start).map(|name| relative_to(dir, name))
}

#[derive(Clone)]
enum FileSet {
    Prepared(Arc<Names>),
    Root {
        root: PathBuf,
        wide: bool,
    },
    /// A picker opened by name may still need to find the project root.
    Around(PathBuf),
}

fn build(cx: &mut Cx<'_>, ctx: &PickerContext) -> Result<SessionSpec, CmdError> {
    let ed = cx.editor();
    let (dir, files) = match chosen_scope(ed, ctx, NAME) {
        Some(Where { dir, wide }) => match take_prepared(ed, ctx.view, &dir) {
            Some(names) => (dir, FileSet::Prepared(names)),
            None => (dir.clone(), FileSet::Root { root: dir, wide }),
        },
        // Opening by name or refreshing an exported list still needs the whole project.
        None => match ned_core::project::root::cached_root(ed, &ctx.dir) {
            Some(Some(root)) => (
                root.dir.clone(),
                FileSet::Root {
                    root: root.dir,
                    wide: false,
                },
            ),
            Some(None) => (
                ctx.dir.clone(),
                FileSet::Root {
                    root: ctx.dir.clone(),
                    wide: false,
                },
            ),
            None => (ctx.dir.clone(), FileSet::Around(ctx.dir.clone())),
        },
    };
    let future = future_of(ed, ctx.view, &dir);
    let source = Files {
        dir: dir.clone(),
        files,
    };
    Ok(spec(dir, Rc::new(source), future))
}

struct Files {
    dir: PathBuf,
    files: FileSet,
}

impl Source for Files {
    fn name(&self) -> &str {
        NAME
    }

    fn category(&self) -> Category {
        Category::File
    }

    fn start(&self, cx: &mut Cx<'_>, req: SourceRequest, sink: CandidateSink) -> Result<(), CmdError> {
        let (dir, files) = (self.dir.clone(), self.files.clone());
        cx.spawn(TaskScope::Detached, "complete.files", move |core| {
            Box::pin(async move {
                let listed = match files {
                    FileSet::Prepared(names) => Ok((dir, names)),
                    FileSet::Root { root, wide } => list_root(&core, root, wide, &req.cancel).await,
                    FileSet::Around(from) => match project_or(&core, &from).await {
                        Ok(root) => list_root(&core, root, false, &req.cancel).await,
                        Err(err) => Err(err),
                    },
                };
                let (dir, names) = match listed {
                    Ok(listed) => listed,
                    Err(err) => {
                        if req.failure.is_some() {
                            req.failed(&core.services().core, err.to_string());
                        } else {
                            let _ = core.update(|cx| cx.editor().report_error("project files", &err));
                        }
                        sink.close();
                        return;
                    }
                };
                let cancel = req.cancel.clone();
                let job = core.services().cpu.run(Prio::Interactive, cancel, move |cancel| {
                    stream(&names, &dir, &sink, cancel);
                    sink.close();
                });
                // Cancellation drops the job's sink and closes the stream even if the job never ran.
                let _ = job.await;
            })
        });
        Ok(())
    }
}

async fn list_root(
    core: &AsyncCx,
    root: PathBuf,
    wide: bool,
    cancel: &CancelToken,
) -> Result<(PathBuf, Arc<Names>), CmdError> {
    let files = project_files(core, &root, wide, cancel).await?;
    let names = Names {
        files,
        parent: PathBuf::new(),
    };
    Ok((root, Arc::new(names)))
}

/// Record the visited path once. The prompt skips its relative answer.
fn remember(core: &AsyncCx, path: &Path) {
    core.services().store.history_add(
        ned_core::prompt::history::FILES,
        HistoryValue::now(&abbreviate(path)),
    );
}

async fn list_project(core: &AsyncCx, inv: &Invocation, wide: bool) -> Result<(PathBuf, Names), CmdError> {
    let here = buffer_dir(core, inv)?;
    let root = project_or(core, &here).await?;
    let files = {
        let _activity = ned_core::redisplay::modeline::RunningActivity::begin(
            core,
            "project.find_file",
            format!("Listing files in {}", abbreviate(&root)),
        )?;
        let quit = CancelToken::quit_scoped(&core.services().interrupt.quit);
        cancellable(&quit, project_files(core, &root, wide, &inv.cancel)).await??
    };
    if files.is_empty() {
        return Err(CmdError::user("Empty file list"));
    }
    let names = core
        .services()
        .cpu
        .run(Prio::Interactive, inv.cancel.clone(), move |_| {
            let parent = common_parent(&files);
            Names { files, parent }
        })
        .await?;
    Ok((root, names))
}

fn find_file(core: AsyncCx, inv: Invocation, _: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let wide = matches!(inv.prefix, Prefix::Universal(_));
        let ((root, names), asker) = look_up(&core, &inv, list_project(&core, &inv, wide)).await?;
        let dir = root.join(&names.parent);
        let view = inv.view;
        let prepared = Prepared {
            view,
            dir: dir.clone(),
            names: Arc::new(names),
        };
        core.update(|cx| cx.editor().ext.get_or_default::<Listings>().0.push(prepared))?;
        let at = Where {
            dir: dir.clone(),
            wide,
        };
        let choice = pick_in(&core, asker, NAME, at).await;
        // A picker that failed before its build took the listing leaves it behind.
        let _ = core.update(|cx| take_prepared(cx.editor(), view, &dir));
        let path = match choice? {
            Choice::Candidate(candidate) => {
                let path = visit::path_of(&candidate, &dir);
                visit::find_at(&core, &inv, &path, candidate.location).await?;
                path
            }
            Choice::Input(text) if text.is_empty() => {
                return Err(CmdError::user("You didn't specify the file"));
            }
            Choice::Input(text) => {
                let name = dir.join(&*text);
                visit::find_file(&core, &inv, &name).await?;
                name
            }
        };
        remember(&core, &path);
        Ok(())
    })
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    session::define_picker(
        reg,
        PickerDef {
            name: Arc::from(NAME),
            build: Rc::new(build),
        },
    )?;
    command(
        reg,
        "project.find_file",
        "Open a file in the current project.\n\n\
         In a Git repository, the list includes tracked files and untracked files that Git doesn't ignore. \
         Other projects use the standard ignore rules. Use `\\[prefix.universal]` to include ignored files.\n\n\
         Use `PATH:N` for line N, `PATH:N:C` for column C, or `PATH:N-M` to select whole lines.",
        find_file,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parent(files: &[&str]) -> PathBuf {
        common_parent(&files.iter().copied().map(PathBuf::from).collect::<Vec<_>>())
    }

    #[test]
    fn the_common_parent_ends_at_a_directory() {
        assert_eq!(parent(&["src/a.rs", "src/ab.rs"]), Path::new("src"));
        assert_eq!(parent(&["src/a/x.rs"]), Path::new("src/a"));
        assert_eq!(parent(&["a.rs", "src/b.rs"]), Path::new(""));
        assert_eq!(parent(&["srcx/a", "src/b"]), Path::new(""));
        assert_eq!(parent(&[]), Path::new(""));
        assert_eq!(parent(&["été/a.txt", "ète/b.txt"]), Path::new(""));
        assert_eq!(parent(&["d/é.txt", "d/è.txt"]), Path::new("d"));
    }

    #[test]
    fn only_the_label_loses_non_unicode_bytes() {
        let files = listed_names(b"./raw-\xff.rs\0", &[], "sub/");
        let path = host_path_of_bytes(b"sub/raw-\xff.rs");
        assert_eq!(files.as_slice(), std::slice::from_ref(&path));
        let dir = Path::new("/project");
        let item = candidate(dir, &files[0]);
        assert_eq!(&*item.text, "sub/raw-\u{fffd}.rs");
        assert_eq!(visit::path_of(&item, dir), dir.join(path));
    }

    #[test]
    fn a_drive_like_name_stays_in_its_remote_submodule() {
        let files = listed_names(b"x:notes.rs\0", &[], "lib/");
        assert_eq!(files, [PathBuf::from("lib/x:notes.rs")]);
        let parent = common_parent(&files);
        let dir = Path::new("/ssh:host:/repo").join(&parent);
        let row = candidate(&dir, files[0].strip_prefix(parent).unwrap());
        assert_eq!(
            visit::path_of(&row, &dir),
            Path::new("/ssh:host:/repo/lib/x:notes.rs")
        );
    }

    #[test]
    fn submodule_paths_follow_git_config_and_stay_under_the_root() {
        let text = r#"[submodule "ok"]
            PaTh = "lib space" # checked out
            [submodule "outside"]
            path = "../other"
            [core]
            path = unrelated
        "#;
        assert_eq!(gitmodules_paths(text), ["lib space"]);
    }

    #[test]
    fn the_name_at_point_is_the_run_of_file_name_characters_without_closing_punctuation() {
        assert_eq!(name_in("see src/a.rs.", 6), Some("src/a.rs"));
        assert_eq!(name_in("see src/a.rs.", 4), Some("src/a.rs"), "at its start");
        assert_eq!(name_in("open a.rs", 9), Some("a.rs"), "just after it");
        assert_eq!(name_in("a  b", 2), None, "between names");
        assert_eq!(name_in("--- ", 1), None, "no letter or digit");
        assert_eq!(name_in("(~/x/é.txt)", 3), Some("~/x/é.txt"));
        let windows = name_in(r"see C:\r\a.rs.", 6);
        if ned_platform::path::Style::HOST == ned_platform::path::Style::Windows {
            assert_eq!(windows, Some(r"C:\r\a.rs"), "`\\` separates on Windows");
        } else {
            assert_eq!(windows, Some("C"), "`\\` is no file name character on Unix");
        }
    }
}
