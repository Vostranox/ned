// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Asynchronous package jobs log their steps in `ned-packages`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, ErrorKind, KeymapId, Kinded, ModeId, Prio, UnitId};
use ned_core::buffer::{BufferFlags, BufferKind, BufferSpec};
use ned_core::command::{ArgSpec, ArgValue, Args, CmdError, CmdResult, CommandDef, Handler, Invocation};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::edit::open_tx::{Caps, EditError, Origin};
use ned_core::mode::activate::set_major;
use ned_core::mode::{Detect, ModeDef, ModeKind};
use ned_core::prompt::{Asker, ask};
use ned_core::redisplay::modeline::WorkerActivity;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::view::display_rule::{DisplayAction, DisplayParams, display_buffer};
use ned_platform::fs::RemoveOpts;
use ned_text::HistoryPolicy;

use super::install::{self, CheckoutError, Update};
use super::lock::{self, LockEntry};
use super::spec::{Source, Spec};
use super::{Packages, Registration, State, activate, changed, deactivate, read_lock, resume_dependents};
use crate::plugin::local;
use crate::vm::Vm;

pub(crate) struct Review {
    serial: u64,
    update: Update,
    spec: Spec,
    locked: Option<LockEntry>,
}

pub(super) fn progress(core: &AsyncCx, what: &str) -> Result<WorkerActivity, CmdError> {
    Ok(core.update(|cx| WorkerActivity::begin(cx, what.to_owned(), Some("keyboard.quit_dwim")))?)
}

pub const LOG_BUFFER: &str = "ned-packages";
pub const UPDATE_BUFFER: &str = "ned-packages: update";
pub const STATUS_BUFFER: &str = "ned-packages: status";
const LOG_KIND: &str = "log";
const PACKAGES_KIND: &str = "packages";
pub const UPDATE_MODE: &str = "package-updates";

const SHORT: usize = 8;

fn short(rev: &str) -> &str {
    rev.get(..SHORT).unwrap_or(rev)
}

fn refused(err: EditError) -> CmdError {
    CmdError::failed(err.kind(), &err)
}

pub(crate) fn log(core: &AsyncCx, line: &str) {
    let appended = core.update(|cx| -> CmdResult {
        let ed = cx.editor();
        let b = match ed.buffers.find(LOG_KIND, LOG_BUFFER) {
            Some(b) => b,
            None => ed.create_buffer(BufferSpec::log(LOG_BUFFER)),
        };
        ed.flush(b);
        let end = ed.buffers.get(b).map_or(0, |buffer| buffer.text().len());
        let mut tx = cx
            .edit_with(b, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
            .map_err(refused)?;
        tx.insert(end, &format!("{line}\n")).map_err(refused)?;
        // Diagnostics must survive rollback of the command's last editing segment.
        ned_core::edit::commit::commit_buffer(cx, b);
        Ok(())
    });
    match appended {
        Ok(Ok(())) => {}
        Ok(Err(err)) => tracing::warn!(target: "ned_lua", "the package log: {err}"),
        Err(err) => tracing::warn!(target: "ned_lua", "the package log: {err}"),
    }
}

fn show(cx: &mut Cx<'_>, name: &str, mode: Option<ModeId>, text: &str) -> Result<BufferId, CmdError> {
    let ed = cx.editor();
    let b = match ed.buffers.find(PACKAGES_KIND, name) {
        Some(b) => b,
        None => ed.create_buffer(BufferSpec {
            history: HistoryPolicy::None,
            flags: BufferFlags::READ_ONLY | BufferFlags::NO_LINE_NUMBERS,
            ..BufferSpec::new(name, BufferKind::Special).tool(PACKAGES_KIND)
        }),
    };
    let len = ed.buffers.get(b).map_or(0, |buffer| buffer.text().len());
    let mut tx = cx
        .edit_with(b, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO)
        .map_err(refused)?;
    tx.replace(0..len, text).map_err(refused)?;
    if let Some(mode) = mode {
        set_major(cx, b, mode).map_err(|err| CmdError::user(err.to_string()))?;
    }
    let params = DisplayParams {
        select: true,
        ..DisplayParams::PLAIN
    };
    display_buffer(cx, b, DisplayAction::Other, params);
    Ok(b)
}

struct Job<'a> {
    core: &'a AsyncCx,
    packages: &'a Rc<Packages>,
    writer: lock::Writer,
    done: Vec<String>,
    unsaved: bool,
    load_failures: usize,
    recovery_error: Option<CmdError>,
}

impl<'a> Job<'a> {
    async fn open(core: &'a AsyncCx, packages: &'a Rc<Packages>) -> Result<(Self, lock::Lockfile), CmdError> {
        let (writer, lock) = lock::Writer::open(core).await?;
        Ok((
            Self {
                core,
                packages,
                writer,
                done: Vec::new(),
                unsaved: false,
                load_failures: 0,
                recovery_error: None,
            },
            lock,
        ))
    }

    /// This lock entry can change while other packages build.
    async fn unchanged(&self, name: &str, expected: Option<&LockEntry>) -> bool {
        match self.writer.unchanged(self.core, name, expected).await {
            Ok(same) => same,
            Err(err) => {
                log(self.core, &format!("the lockfile: {err}"));
                false
            }
        }
    }

    /// A replacement can use the same build. Its own loader runs its config after we release the checkout.
    async fn publish(&mut self, spec: &Spec, serial: u64, expected: Option<&LockEntry>, entry: &LockEntry) {
        let name = &spec.name;
        if !self.packages.still_requested(self.core, spec).await {
            return;
        }
        match self.writer.write(self.core, name, expected, entry).await {
            Ok(false) => {
                self.unsaved = true;
                let why = "lockfile changed during checkout";
                log(self.core, &format!("{name}: {why}"));
                deactivate(self.core, self.packages, name, serial);
                self.packages.current(name, serial, |p| {
                    p.settle(State::Stale);
                    p.rev = Some(entry.rev.clone());
                    p.tag.clone_from(&entry.tag);
                    p.error = Some(why.to_owned());
                });
                return;
            }
            Err(err) => {
                self.unsaved = true;
                log(self.core, &format!("the lockfile: {err}"));
            }
            Ok(true) => {}
        }
        self.done.push(name.clone());
        let load = self.packages.current(name, serial, |p| {
            if expected.is_none() && p.rev.as_ref() == Some(&entry.rev) && p.state != State::Stale {
                // A retry of just the lock write leaves the running package alone.
                return false;
            }
            p.rev = Some(entry.rev.clone());
            p.tag.clone_from(&entry.tag);
            p.settle(State::Pending);
            true
        });
        if load != Some(true) {
            return;
        }
        activate(self.core, self.packages, name, serial).await;
        if let Some((State::Failed, error)) = self
            .packages
            .current(name, serial, |p| (p.state, p.error.clone()))
        {
            self.load_failures += 1;
            log(self.core, &format!("{name}: {}", error.unwrap_or_default()));
        }
    }

    fn failed(&mut self, name: &str, serial: u64, err: &CheckoutError, cancel: &CancelToken) {
        let lost = matches!(err, CheckoutError::Recovery(_));
        if cancel.is_cancelled() && !lost {
            return;
        }
        let message = format!("{name}: {err}");
        log(self.core, &message);
        if lost {
            deactivate(self.core, self.packages, name, serial);
            // Return this as the command error so a final Quit cannot hide it.
            self.recovery_error = Some(CmdError::UserLiteral(Arc::from(format!(
                "[ned][error] {message}"
            ))));
        }
        self.packages.current(name, serial, |p| {
            if lost {
                p.rev = None;
                p.tag = None;
            }
            // A failed fetch or a successful rollback leaves the previous activation intact.
            if lost || !matches!(p.state, State::Loaded | State::Lazy) {
                p.settle(State::Failed);
            }
            p.error = Some(err.to_string());
        });
    }

    fn finish(&self, kind: &str, summary: &mut String) {
        if !self.done.is_empty() {
            changed(self.core, kind, &self.done);
        }
        if self.unsaved {
            summary.push_str(", lockfile not saved");
        }
        if self.load_failures > 0 {
            let _ = write!(
                summary,
                ", {} failed to load (see {LOG_BUFFER})",
                self.load_failures
            );
        }
    }

    fn outcome(self, cancel: &CancelToken) -> CmdResult {
        if let Some(err) = self.recovery_error {
            return Err(err);
        }
        cancel.check()?;
        Ok(())
    }
}

/// The caller holds the package job lock.
pub(crate) async fn install_all(
    core: &AsyncCx,
    packages: &Rc<Packages>,
    names: &[Registration],
    kind: &str,
    cancel: &CancelToken,
) -> CmdResult {
    let (mut job, lock) = match ned_core::command::cancellable(cancel, Job::open(core, packages)).await? {
        Ok(pair) => pair,
        Err(err) => {
            log(core, &format!("pkg.{kind}: {err}"));
            let (reason, status) = if err.kind() == ErrorKind::Busy {
                (err.to_string(), err.to_string())
            } else {
                (
                    format!("the lockfile cannot be read: {err}"),
                    format!("fix the lockfile first: {err}"),
                )
            };
            for (name, serial) in names {
                packages.current(name, *serial, |p| p.error = Some(status.clone()));
            }
            resume_dependents(core, packages);
            let _ = core.update(|cx| {
                cx.editor()
                    .message(format!("[ned] pkg.{kind}: nothing done, {reason}"));
            });
            return Ok(());
        }
    };
    for (name, serial) in names {
        if cancel.is_cancelled() {
            break;
        }
        let serial = *serial;
        let Some((spec, dir)) = packages.current(name, serial, |p| (p.spec.clone(), p.dir.clone())) else {
            continue;
        };
        let Source::Git(url) = &spec.source else {
            continue;
        };
        let Ok(_checkout) = ned_core::command::cancellable(cancel, packages.checkout(&dir)).await else {
            break;
        };
        let expected = lock.packages.get(name);
        if !spec.enabled
            || !job.unchanged(name, expected).await
            || packages.current(name, serial, |_| ()).is_none()
        {
            log(core, &format!("{name}: package changed during {kind}"));
            continue;
        }
        log(core, &format!("{name}: {kind} from {url}"));
        let work = packages.start_work(&spec, cancel);
        match install::checkout_package(core, &work.cancel, &spec, &dir, expected).await {
            Ok(entry) => {
                let tag = entry
                    .tag
                    .as_deref()
                    .map(|t| format!(" ({t})"))
                    .unwrap_or_default();
                log(core, &format!("{name}: at {}{tag}", short(&entry.rev)));
                job.publish(&spec, serial, expected, &entry).await;
            }
            Err(err) => job.failed(name, serial, &err, &work.cancel),
        }
        resume_dependents(core, packages);
    }
    let mut summary = match names.len() - job.done.len() {
        0 => format!("[ned] pkg.{kind}: {} package(s) done", job.done.len()),
        n => format!(
            "[ned] pkg.{kind}: {} done, {n} failed (see {LOG_BUFFER})",
            job.done.len()
        ),
    };
    job.finish(kind, &mut summary);
    if !cancel.is_cancelled() || job.unsaved {
        let _ = core.update(|cx| cx.editor().message(summary));
    }
    job.outcome(cancel)
}

/// A receipt without a lock entry still needs publication.
/// Sync also picks up lockfile changes made since startup.
async fn requested(core: &AsyncCx, packages: &Packages, sync: bool) -> Result<Vec<Registration>, CmdError> {
    let lock = match read_lock(core).await {
        Ok(lock) => Some(lock),
        Err(err) if sync => return Err(CmdError::user(err)),
        // The writer reports an unreadable lock for a requested install.
        Err(_) => None,
    };
    let candidates: Vec<_> = packages
        .list
        .borrow()
        .iter()
        .filter(|p| {
            p.spec.enabled
                && (matches!(p.spec.source, Source::Git(_)) || (!sync && p.state == State::Missing))
        })
        .map(|p| {
            (
                p.registration(),
                p.state,
                p.dir.clone(),
                p.rev.is_some(),
                p.spec.source.locator(),
            )
        })
        .collect();
    let mut names = Vec::new();
    for (registration, state, dir, installed, url) in candidates {
        let locked = lock.as_ref().and_then(|l| l.packages.get(&registration.0));
        let needed = if sync || state == State::Failed {
            match install::inspect(core, &dir, &url, locked).await {
                Ok(Some(entry)) => locked.map_or(lock.is_some(), |l| sync && l.rev != entry.rev),
                Ok(None) | Err(_) => true,
            }
        } else {
            state == State::Missing || (installed && lock.is_some() && locked.is_none())
        };
        if needed {
            names.push(registration);
        }
    }
    Ok(names)
}

fn install_command(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let packages = Packages::of_core(&core)?;
        let _activity = progress(&core, "pkg.install")?;
        let _job = ned_core::command::cancellable(&inv.cancel, packages.job(&core, "pkg.install")).await?;
        inv.cancel.check()?;
        let names = requested(&core, &packages, false).await?;
        if names.is_empty() {
            return Err(CmdError::user("Every package is installed"));
        }
        install_all(&core, &packages, &names, "install", &inv.cancel).await
    })
}

fn sync_command(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let packages = Packages::of_core(&core)?;
        let _activity = progress(&core, "pkg.sync")?;
        let _job = ned_core::command::cancellable(&inv.cancel, packages.job(&core, "pkg.sync")).await?;
        inv.cancel.check()?;
        let names = requested(&core, &packages, true).await?;
        if names.is_empty() {
            return Err(CmdError::user("The packages match the lockfile"));
        }
        install_all(&core, &packages, &names, "sync", &inv.cancel).await
    })
}

fn review_text<'a>(updates: impl IntoIterator<Item = &'a Update>) -> String {
    let mut text = String::from("Package updates\n");
    for u in updates {
        let from = u.old.tag.as_deref().unwrap_or_else(|| short(&u.old.rev));
        let to = u.new.tag.as_deref().unwrap_or_else(|| short(&u.new.rev));
        let major = if u.major { "  MAJOR" } else { "" };
        let _ = writeln!(
            text,
            "\n{}{major}  {from}..{to}  ({}..{})",
            u.name,
            short(&u.old.rev),
            short(&u.new.rev)
        );
        for line in u.log.lines() {
            let _ = writeln!(text, "    {line}");
        }
    }
    text
}

fn update_command(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let packages = Packages::of_core(&core)?;
        let _activity = progress(&core, "pkg.update")?;
        let _job = ned_core::command::cancellable(&inv.cancel, packages.job(&core, "pkg.update")).await?;
        inv.cancel.check()?;
        let candidates: Vec<_> = packages
            .list
            .borrow()
            .iter()
            .filter(|p| {
                matches!(p.spec.source, Source::Git(_))
                    && matches!(p.state, State::Loaded | State::Lazy | State::Failed)
            })
            .map(|p| {
                (
                    p.spec.clone(),
                    p.dir.clone(),
                    p.rev.clone(),
                    p.tag.clone(),
                    p.serial,
                )
            })
            .collect();
        let _checkouts = if candidates.is_empty() {
            None
        } else {
            Some(ned_core::command::cancellable(&inv.cancel, lock::checkouts(&core)).await??)
        };
        let lock = read_lock(&core).await.map_err(CmdError::user)?;
        let mut updates = Vec::new();
        let mut checked = 0;
        let mut failed = 0;
        for (spec, dir, rev, tag, serial) in candidates {
            if packages.current(&spec.name, serial, |_| ()).is_none() {
                continue;
            }
            let current = match (lock.packages.get(&spec.name), rev) {
                (Some(locked), _) => locked.clone(),
                (None, Some(rev)) => LockEntry {
                    source: spec.source.locator(),
                    version: spec.version_text.clone(),
                    rev,
                    tag,
                    updated: None,
                },
                (None, None) => continue,
            };
            checked += 1;
            log(&core, &format!("{}: fetching", spec.name));
            let work = packages.start_work(&spec, &inv.cancel);
            match install::check_update(&core, &work.cancel, &spec, &dir, &current).await {
                Ok(Some(update)) => updates.push(Review {
                    serial,
                    update,
                    locked: lock.packages.get(&spec.name).cloned(),
                    spec,
                }),
                Ok(None) => log(&core, &format!("{}: up to date", spec.name)),
                Err(err) => {
                    failed += 1;
                    log(&core, &format!("{}: {err}", spec.name));
                }
            }
            inv.cancel.check()?;
        }
        let incomplete = format!("{failed} package check(s) failed (see {LOG_BUFFER})");
        if updates.is_empty() {
            core.update(|cx| {
                packages.updates.take();
                close_review(cx.editor());
            })?;
            return Err(CmdError::user(if checked == 0 {
                "No installed package to update (\\[pkg.install])".into()
            } else if failed > 0 {
                incomplete
            } else {
                "The packages are up to date".into()
            }));
        }
        core.update(|cx| {
            let mode = ned_core::mode::named(cx.editor(), UPDATE_MODE);
            let mut text = review_text(updates.iter().map(|r| &r.update));
            if failed > 0 {
                let _ = writeln!(text, "\n{incomplete}");
            }
            show(cx, UPDATE_BUFFER, mode, &text)?;
            *packages.updates.borrow_mut() = updates.into();
            Ok(())
        })?
    })
}

fn close_review(ed: &mut ned_core::Editor) {
    if let Some(b) = ed.buffers.find(PACKAGES_KIND, UPDATE_BUFFER) {
        ed.kill_buffer(b);
    }
}

fn apply_command(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let packages = Packages::of_core(&core)?;
        let updates = Rc::clone(&packages.updates.borrow());
        let no_review = || CmdError::user("No package updates to apply (\\[pkg.update])");
        if updates.is_empty() {
            return Err(no_review());
        }
        let _activity = progress(&core, "pkg.update_apply")?;
        let _job =
            ned_core::command::cancellable(&inv.cancel, packages.job(&core, "pkg.update_apply")).await?;
        inv.cancel.check()?;
        if !Rc::ptr_eq(&updates, &packages.updates.borrow()) {
            return Err(no_review());
        }
        let (mut job, _) = ned_core::command::cancellable(&inv.cancel, Job::open(&core, &packages))
            .await?
            .map_err(|err| CmdError::user(format!("Nothing applied: {err}")))?;
        inv.cancel.check()?;
        if !Rc::ptr_eq(&updates, &packages.updates.borrow()) {
            return Err(no_review());
        }
        packages.updates.take();
        for review in updates.iter() {
            if inv.cancel.is_cancelled() {
                break;
            }
            let update = &review.update;
            let Ok(_checkout) =
                ned_core::command::cancellable(&inv.cancel, packages.checkout(&update.dir)).await
            else {
                break;
            };
            if !job.unchanged(&update.name, review.locked.as_ref()).await
                || packages.current(&update.name, review.serial, |_| ()).is_none()
            {
                log(&core, &format!("{}: package changed since review", update.name));
                continue;
            }
            let work = packages.start_work(&review.spec, &inv.cancel);
            match install::apply(&core, &work.cancel, &review.spec, update).await {
                Ok(entry) => {
                    log(
                        &core,
                        &format!("{}: updated to {}", update.name, short(&entry.rev)),
                    );
                    job.publish(&review.spec, review.serial, review.locked.as_ref(), &entry)
                        .await;
                }
                Err(err) => job.failed(&update.name, review.serial, &err, &work.cancel),
            }
            resume_dependents(&core, &packages);
        }
        let mut summary = format!("[ned] Updated {} package(s)", job.done.len());
        job.finish("update", &mut summary);
        if job.done.len() < updates.len() {
            let _ = write!(
                summary,
                ", {} skipped or failed (see {LOG_BUFFER})",
                updates.len() - job.done.len()
            );
        }
        core.update(|cx| {
            let ed = cx.editor();
            close_review(ed);
            ed.message(summary);
        })?;
        job.outcome(&inv.cancel)
    })
}

fn discard_command(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    let packages = Packages::of_editor(cx.editor())?;
    let dropped = packages.updates.take().len();
    let ed = cx.editor();
    close_review(ed);
    ed.message(format!("Discarded {dropped} package update(s)"));
    Ok(())
}

/// Keep named checkouts and any checkout containing a package, including a local development tree.
async fn unused(core: &AsyncCx, packages: &Packages) -> Result<Vec<PathBuf>, CmdError> {
    let dir = core
        .read(|r| super::checkout_root(r.editor()))?
        .ok_or_else(|| CmdError::user("This ned has no data directory"))?;
    let Ok(entries) = core.services().vfs.list_dir(&dir).await else {
        return Ok(Vec::new());
    };
    let names = packages.names();
    let candidates: Vec<_> = entries
        .iter()
        .filter(|e| e.stat.kind == ned_platform::fs::FileKind::Dir)
        .filter(|e| !names.iter().any(|n| e.name.to_str() == Some(n.as_str())))
        .map(|e| dir.join(&e.name))
        .collect();
    if candidates.is_empty() {
        return Ok(candidates);
    }
    let vm = Vm::of(core).ok_or_else(|| CmdError::user("no Lua VM"))?;
    let local = local::Packages::of(vm.lua()).map_err(|e| CmdError::user(e.to_string()))?;
    let mut roots: Vec<_> = local.list.borrow().iter().map(|p| p.dir.clone()).collect();
    for package in packages.list.borrow().iter() {
        roots.push(package.dir.clone());
        if let Source::Git(url) = &package.spec.source
            && Path::new(url).is_absolute()
        {
            roots.push(PathBuf::from(url));
        }
    }
    Ok(core
        .services()
        .cpu
        .run(Prio::Io, CancelToken::never(), move |_| {
            let real: Vec<_> = roots
                .iter()
                .filter_map(|p| ned_platform::path::canonical(p).ok())
                .collect();
            candidates
                .into_iter()
                .filter(|dir| {
                    !roots.iter().any(|p| p.starts_with(dir))
                        && ned_platform::path::canonical(dir)
                            .is_ok_and(|target| !real.iter().any(|p| p.starts_with(&target)))
                })
                .collect()
        })
        .await?)
}

fn clean_command(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let packages = Packages::of_core(&core)?;
        let old = unused(&core, &packages).await?;
        if old.is_empty() {
            return Err(CmdError::user("No unused package checkouts"));
        }
        let shown: Vec<String> = old
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        let spec = ArgSpec::YesNo {
            prompt: Arc::from(format!(
                "Delete {} unused package checkout(s) ({})? ",
                old.len(),
                shown.join(", ")
            )),
        };
        if ask(&core, Asker::of(&inv), &spec, None).await? != ArgValue::Bool(true) {
            return Ok(());
        }
        let _activity = progress(&core, "pkg.clean")?;
        let _job = ned_core::command::cancellable(&inv.cancel, packages.job(&core, "pkg.clean")).await?;
        let checkouts = ned_core::command::cancellable(&inv.cancel, lock::checkouts(&core)).await??;
        inv.cancel.check()?;
        let cleaning = inv.cancel.child();
        packages.cleaning.replace(Some(cleaning.clone()));
        let still_unused = unused(&core, &packages).await?;
        let (claims, old): (Vec<_>, Vec<_>) = old
            .into_iter()
            .filter(|p| still_unused.contains(p))
            .filter_map(|p| packages.try_checkout(&p).map(|claim| (claim, p)))
            .unzip();
        // Quit stops the next deletion. Keep the claims until a removal already in progress finishes.
        let (deleted, failures) = core
            .services()
            .cpu
            .run(Prio::Io, CancelToken::never(), move |_| {
                let _checkouts = checkouts;
                let mut deleted = 0;
                let mut failures = Vec::new();
                for p in old {
                    if cleaning.is_cancelled() {
                        break;
                    }
                    match ned_platform::fs::ops::remove(&p, RemoveOpts { recursive: true }) {
                        Ok(()) => {
                            deleted += 1;
                            if let Err(err) = install::remove_receipt(&p) {
                                failures.push(format!("{}: {err}", p.display()));
                            }
                        }
                        Err(err) => failures.push(format!("{}: {err}", p.display())),
                    }
                }
                (deleted, failures)
            })
            .await?;
        drop(claims);
        packages.cleaning.take();
        inv.cancel.check()?;
        for failure in &failures {
            log(&core, failure);
        }
        core.update(|cx| {
            cx.editor()
                .message(format!("Deleted {deleted} package checkout(s)"));
        })?;
        Ok(())
    })
}

fn status_text(packages: &Packages, local: &[local::Package]) -> String {
    let list = packages.list.borrow();
    if local.is_empty() && list.is_empty() {
        return String::from("No packages. Add one with ned.pkg.add in init.lua.\n");
    }

    let mut text = String::new();
    if !local.is_empty() {
        text.push_str("Local packages (pkg.reload)\n\n");
        for p in local {
            let version = p
                .manifest
                .as_ref()
                .and_then(|m| m.version.as_deref())
                .unwrap_or("-");
            let _ = writeln!(
                text,
                "{:<16} {:<10}  {version}  {}",
                p.name,
                p.state.name(),
                p.dir.display()
            );
            if let Some(err) = &p.error {
                let _ = writeln!(text, "    error: {err}");
            }
        }
    }

    if list.is_empty() {
        return text;
    }
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str("Managed packages (pkg.install, pkg.update, pkg.sync, pkg.clean)\n\n");
    for p in list.iter() {
        let at = match (&p.rev, &p.tag) {
            (Some(rev), Some(tag)) => format!("{} ({tag})", short(rev)),
            (Some(rev), None) => short(rev).to_owned(),
            _ => "-".to_owned(),
        };
        let lazy = if p.state != State::Lazy && p.lazy.any() {
            " lazy"
        } else {
            ""
        };
        let time = p.millis.map(|ms| format!(" {ms:.1} ms")).unwrap_or_default();
        let _ = writeln!(
            text,
            "{:<16} {:<10}{lazy}{time}  {at}  {}",
            p.spec.name,
            p.state.name(),
            p.spec.source.locator()
        );
        if let Some(err) = &p.error {
            let _ = writeln!(text, "    error: {err}");
        }
    }
    text
}

fn status_command(cx: &mut Cx<'_>, _inv: &Invocation, _args: &Args) -> CmdResult {
    let vm = cx
        .editor()
        .ext
        .get::<Vm>()
        .ok_or_else(|| CmdError::user("no Lua VM"))?;
    let packages = Packages::of(vm.lua()).map_err(|err| CmdError::user(err.to_string()))?;
    let local = local::Packages::of(vm.lua()).map_err(|err| CmdError::user(err.to_string()))?;
    let text = status_text(&packages, &local.list.borrow());
    show(cx, STATUS_BUFFER, None, &text).map(drop)
}

fn update_mode(parent: Option<ModeId>) -> ModeDef {
    ModeDef {
        id: ModeId(0),
        name: Arc::from(UPDATE_MODE),
        kind: ModeKind::Major,
        parent,
        extra_parents: Default::default(),
        lighter: Some(Arc::from("Updates")),
        keymap: KeymapId(0),
        options: Vec::new(),
        detect: Detect::default(),
        language: None,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner: UnitId::default(),
        doc: Arc::from(
            "The review of package updates: `\\<package-updates>\\[pkg.update_apply]` applies them, `\\[pkg.update_discard]` discards them, `\\[window.quit]` leaves.",
        ),
    }
}

const COMMANDS: [(&str, &str); 7] = [
    (
        "pkg.install",
        "Install the packages that are not installed yet (at their locked commit if any).",
    ),
    (
        "pkg.update",
        "Fetch the packages and list their updates for review: \\<package-updates>\\[pkg.update_apply] applies them, \\[pkg.update_discard] discards them.",
    ),
    (
        "pkg.update_apply",
        "Apply the reviewed package updates: check out, build, lock.",
    ),
    ("pkg.update_discard", "Discard the reviewed package updates."),
    ("pkg.sync", "Make the package checkouts match the lockfile."),
    (
        "pkg.clean",
        "Delete the package checkouts no ned.pkg.add names, after a question.",
    ),
    (
        "pkg.status",
        "Show local and managed packages, their load state and any errors.",
    ),
];

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let page = ned_core::mode::named(reg.editor(), "page");
    reg.mode(update_mode(page))?;
    let handlers = [
        Handler::Async(install_command),
        Handler::Async(update_command),
        Handler::Async(apply_command),
        Handler::Sync(discard_command),
        Handler::Async(sync_command),
        Handler::Async(clean_command),
        Handler::Sync(status_command),
    ];
    for ((name, doc), handler) in COMMANDS.into_iter().zip(handlers) {
        reg.command(CommandDef::anywhere(name, doc, handler))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_commit_never_cuts_a_character() {
        assert_eq!(short(&"a".repeat(40)), "aaaaaaaa");
        assert_eq!(short("abc"), "abc");
        assert_eq!(short("aaaaaaaéaaa"), "aaaaaaaéaaa", "byte 8 is inside `é`");
    }
}
