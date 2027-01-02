// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Comparison bases are live buffers or Git snapshots. Decode snapshots with the visited
//! file's settings so unchanged bytes compare equal.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, Prio, defer_drop};
use ned_proc::{Capture, ChildContext, ExitStatus, JobIo, JobSpec, KillPolicy, Owner, Session};
use ned_text::{Anchor, Gravity, HistoryPolicy, Text, TextMeta};

use crate::buffer::kind::GIT;
use crate::buffer::{Buffer, BufferFlags, BufferKind, BufferSpec};
use crate::command::def::CmdError;
use crate::cx::{AsyncCx, Cx};
use crate::edit::open_tx::{Caps, Origin};
use crate::files::diff::FileChange;
use crate::files::encoding::{FileForm, decode_again, raw_view};
use crate::files::marks::GitText;
use crate::files::sync::FileSync;
use crate::project::trust::{GitOptions, repositories};

/// A truncated base would make the rest of the file look added.
const BLOB_LIMIT: usize = 256 << 20;

/// Registered by ned-git-ui. Without it the revision prompt reads plain text.
pub const REVISIONS: &str = "git-recent-revisions";

pub fn revision_name(file: &str, rev: &str) -> String {
    format!("{file} @ {}", short_rev(rev))
}

pub fn short_rev(rev: &str) -> &str {
    let full_hash = matches!(rev.len(), 40 | 64) && rev.bytes().all(|b| b.is_ascii_hexdigit());
    if full_hash { &rev[..7] } else { rev }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Base {
    Revision(Arc<str>),
    Index,
    Buffer(BufferId),
    Stage(Stage),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Stage {
    /// The merge's base, the common ancestor (stage 1; none for a file both sides added).
    Base,
    Ours,
    Theirs,
}

impl Stage {
    fn number(self) -> u8 {
        match self {
            Stage::Base => 1,
            Stage::Ours => 2,
            Stage::Theirs => 3,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Stage::Base => "base",
            Stage::Ours => "ours",
            Stage::Theirs => "theirs",
        }
    }
}

impl Base {
    pub fn head() -> Base {
        Base::Revision(Arc::from("HEAD"))
    }

    /// `./` makes Git resolve the name from the file's directory, where `git show` runs.
    fn object(&self, file: &Path) -> Option<OsString> {
        let mut object = OsString::from(match self {
            Base::Revision(rev) => format!("{rev}:./"),
            Base::Index => ":./".to_owned(),
            Base::Stage(stage) => format!(":{}:./", stage.number()),
            Base::Buffer(_) => return None,
        });
        object.push(file.file_name()?);
        Some(object)
    }

    pub fn git_name(&self) -> Option<&str> {
        match self {
            Base::Revision(rev) => Some(rev),
            Base::Index => Some("The index"),
            Base::Stage(stage) => Some(stage.name()),
            Base::Buffer(_) => None,
        }
    }

    fn tag(&self) -> &str {
        match self {
            Base::Revision(rev) => rev,
            Base::Index => "index",
            Base::Stage(stage) => stage.name(),
            Base::Buffer(_) => "",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Decoded {
    pub text: Text,
    /// Escapes or replacement characters stand in for file bytes.
    pub raw: bool,
}

/// A missing file counts as empty so every line of a new file appears added.
pub async fn read_git(
    core: &AsyncCx,
    file: &Path,
    base: &Base,
    form: FileForm,
    cancel: &CancelToken,
) -> Result<Decoded, CmdError> {
    Ok(show(core, file, base, form, cancel).await?.unwrap_or_default())
}

/// `None` means the path is absent at this base.
pub async fn show(
    core: &AsyncCx,
    file: &Path,
    base: &Base,
    form: FileForm,
    cancel: &CancelToken,
) -> Result<Option<Decoded>, CmdError> {
    let object = base
        .object(file)
        .ok_or_else(|| CmdError::user("Only a git base is read from git"))?;
    let finished = git(core, file, vec![OsString::from("show"), object], cancel).await?;
    if finished.exit.status != ExitStatus::Code(0) {
        let said = String::from_utf8_lossy(&finished.stderr);
        // Git also reports a missing stage when both sides added the file.
        let absent = [
            "exists on disk, but not in",
            "does not exist in",
            "but not at stage",
        ];
        if absent.iter().any(|a| said.contains(a)) {
            return Ok(None);
        }
        return Err(first_line(&said, "git show failed"));
    }
    if finished.truncated {
        return Err(CmdError::user(format!(
            "The file at {} is over 256 MiB: too large to compare",
            base.tag()
        )));
    }
    let bytes = finished.stdout;
    let text = core
        .services()
        .cpu
        .run(Prio::Interactive, cancel.clone(), move |_| decoded(&bytes, form))
        .await
        .map_err(|_| CmdError::Cancelled)?;
    Ok(Some(text))
}

/// Run on the CPU pool. Decoding large blobs can block the editor.
pub fn decoded(bytes: &[u8], form: FileForm) -> Decoded {
    match decode_again(bytes, form) {
        Ok((text, _)) => Decoded { text, raw: false },
        Err(_) => Decoded {
            text: raw_view(bytes),
            raw: true,
        },
    }
}

/// Inward-facing anchors enclose the snapshot text that edits may have left behind.
struct Raw {
    start: Anchor,
    end: Anchor,
}

/// Record the last decode even if the new text looks exactly like the old escapes.
pub fn set_raw(buffer: &mut Buffer, raw: bool) {
    if raw {
        let len = buffer.text().len();
        let anchors = buffer.anchors_mut();
        let raw = Raw {
            start: anchors.hold(0, Gravity::Right),
            end: anchors.hold(len, Gravity::Left),
        };
        buffer.ext.insert(raw);
    } else {
        buffer.ext.remove::<Raw>();
    }
}

/// A snapshot has no undo history. Once its entire contents have been replaced,
/// the new document's history starts with the user's text.
pub(super) fn detach_snapshot(buffer: &mut Buffer) {
    buffer.ext.remove::<GitText>();
    if let Some(raw) = buffer.ext.get::<Raw>()
        && buffer.open_tx().is_none_or(|tx| tx.is_empty())
        && let Some(start) = buffer.anchors().pos(raw.start.id())
        && let Some(end) = buffer.anchors().pos(raw.end.id())
        && start >= end
    {
        set_raw(buffer, false);
    }
}

/// Copying a raw view would write display escapes into the other buffer.
pub fn check_source(buffer: &Buffer) -> Result<(), CmdError> {
    if raw(buffer) {
        return Err(CmdError::user("Cannot take lines from a raw view"));
    }
    Ok(())
}

fn file_args(command: &[&str], file: &Path) -> Option<Vec<OsString>> {
    let mut args = vec![OsString::from("--literal-pathspecs")];
    args.extend(command.iter().map(OsString::from));
    args.push(OsString::from("--"));
    args.push(file.file_name()?.to_owned());
    Some(args)
}

/// Git uses seven unless conflict-marker-size is a positive integer.
pub fn marker_size(value: &[u8]) -> usize {
    std::str::from_utf8(value)
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&n| n > 0)
        .unwrap_or(7)
}

pub async fn file_marker_size(core: &AsyncCx, file: &Path, cancel: &CancelToken) -> Option<usize> {
    let args = file_args(&["check-attr", "-z", "conflict-marker-size"], file)?;
    let out = git(core, file, args, cancel).await.ok()?;
    Some(marker_size(out.stdout.split(|&b| b == 0).nth(2)?))
}

/// `None` means Git is unavailable or the file is outside a work tree.
pub async fn unmerged(core: &AsyncCx, file: &Path, cancel: &CancelToken) -> Option<bool> {
    let args = file_args(&["ls-files", "-u"], file)?;
    let finished = git(core, file, args, cancel).await.ok()?;
    (finished.exit.status == ExitStatus::Code(0)).then(|| !finished.stdout.is_empty())
}

fn first_line(said: &str, fallback: &str) -> CmdError {
    let line = said.lines().next().unwrap_or(fallback).trim();
    CmdError::user(line.trim_start_matches("fatal: ").to_owned())
}

pub async fn stage(core: &AsyncCx, file: &Path, cancel: &CancelToken) -> Result<(), CmdError> {
    let args = file_args(&["add"], file).ok_or_else(|| CmdError::user("No file to stage"))?;
    let finished = git(core, file, args, cancel).await?;
    if finished.exit.status != ExitStatus::Code(0) {
        return Err(first_line(
            &String::from_utf8_lossy(&finished.stderr),
            "git add failed",
        ));
    }
    Ok(())
}

/// [`show`] matches Git's C-locale errors. Repository-configured programs require trust.
/// Prevent Git from treating an untrusted subdirectory as a bare repository.
async fn git(
    core: &AsyncCx,
    file: &Path,
    args: Vec<OsString>,
    cancel: &CancelToken,
) -> Result<ned_proc::Finished, CmdError> {
    let dir = file
        .parent()
        .map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
    let services = core.services();
    let stage = args.iter().any(|arg| arg == "add");
    let options = match core.read(|r| repositories(r.editor()))? {
        Some(programs) => {
            programs
                .options(core.clone(), dir.clone(), stage, cancel.clone())
                .await?
        }
        None => GitOptions::default(),
    };
    let only_dot_git = ["-c", "safe.bareRepository=explicit"].map(OsString::from);
    let mut extra_env = vec![
        (OsString::from("LC_MESSAGES"), Some(OsString::from("C"))),
        (OsString::from("LANGUAGE"), None),
        (OsString::from("GIT_OPTIONAL_LOCKS"), Some(OsString::from("0"))),
    ];
    extra_env.extend(options.env);
    let spec = JobSpec {
        program: services.env.program("git".as_ref()),
        args: only_dot_git.into_iter().chain(options.args).chain(args).collect(),
        cwd: dir,
        context: ChildContext::Job,
        extra_env,
        io: JobIo::Pipes {
            stdin: false,
            stdout: Capture::Collect { limit: BLOB_LIMIT },
            stderr: Capture::Collect { limit: 4 << 10 },
        },
        input: None,
        label: "git".to_owned(),
        session: Session::Group,
        owner: Owner::Feature("compare"),
        kill: KillPolicy::immediate(),
        cancel: cancel.clone(),
        query_on_exit: false,
    };
    services
        .jobs
        .run(spec)
        .await
        .map_err(|err| CmdError::user(err.to_string()))
}

/// Set the mode for display only, without hooks or a language server.
pub fn git_buffer(cx: &mut Cx<'_>, file: &Path, base: &Base, read: Decoded) -> Result<BufferId, CmdError> {
    let Decoded { text, raw } = read;
    let name = revision_name(
        &file.file_name().map(|n| n.to_string_lossy()).unwrap_or_default(),
        base.tag(),
    );
    let dir = file
        .parent()
        .map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
    let spec = BufferSpec {
        history: HistoryPolicy::None,
        ..BufferSpec::new(&name, BufferKind::Special)
            .tool(GIT)
            .in_dir(dir)
            .with_text(text.clone())
            .with_flags(BufferFlags::READ_ONLY)
    };
    let ed = cx.editor();
    let b = ed.create_buffer(spec);
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.ext.insert(GitText);
        set_raw(buffer, raw);
    }
    if let Some(mode) = crate::mode::detect::detect(ed, Some(file), &text) {
        crate::mode::activate::set_major_for_display(cx, b, mode)
            .map_err(|err| CmdError::user(err.to_string()))?;
    }
    cx.emit(crate::event::EventKind::BufferCreated, Some(b), Vec::new());
    Ok(b)
}

/// An editable base must reread the same object, in the same way, as when it opened.
#[derive(Clone, Copy)]
pub struct Reader(pub fn(AsyncCx, BufferId, FileForm, CancelToken) -> ReadFuture);

pub type ReadFuture = LocalBoxFuture<'static, Result<Reading, CmdError>>;

/// Install the identity of the read only if the comparison still accepts its text.
pub struct Reading {
    pub text: Text,
    /// Record what was read, even if the text did not change.
    pub accept: Box<dyn FnOnce(&mut Buffer)>,
}

/// A display of bytes that cannot be copied as text. A read-only toggle cannot change that.
struct RawBase {
    was_read_only: bool,
}

pub(crate) fn raw(buffer: &Buffer) -> bool {
    buffer.ext.get::<Raw>().is_some()
        || raw_base(buffer)
        || buffer.ext.get::<FileSync>().is_some_and(FileSync::is_raw)
}

/// Archive members and the staging side of a comparison can lack a
/// lossless encoding even when the displayed text looks editable.
pub(crate) fn raw_base(buffer: &Buffer) -> bool {
    buffer.ext.get::<RawBase>().is_some()
}

/// `None` marks a raw view. Never write its display escapes back to the file.
pub fn read_as(buffer: &mut Buffer, meta: Option<TextMeta>) {
    buffer.set_meta(meta.unwrap_or_default());
    if meta.is_some() {
        if let Some(raw) = buffer.ext.remove::<RawBase>() {
            buffer.flags.set(BufferFlags::READ_ONLY, raw.was_read_only);
        }
    } else {
        if buffer.ext.get::<RawBase>().is_none() {
            buffer.ext.insert(RawBase {
                was_read_only: buffer.flags.contains(BufferFlags::READ_ONLY),
            });
        }
        buffer.flags.insert(BufferFlags::READ_ONLY);
    }
}

/// Diff on the CPU pool. Replacing only changed lines preserves anchors in the rest.
pub fn moved(
    old: &Text,
    new: &Text,
    version: ned_base::Version,
    cancel: &CancelToken,
) -> Result<Option<FileChange>, ned_base::Cancelled> {
    if old == new {
        return Ok(None);
    }
    FileChange::reload(old, new, version, cancel).map(Some)
}

/// A stale result is a successful no-op, including when the buffer has local edits.
pub fn refill(cx: &mut Cx<'_>, b: BufferId, change: FileChange) -> Result<(), CmdError> {
    let ed = cx.editor();
    ed.flush(b);
    if ed
        .buffers
        .get(b)
        .is_none_or(|buffer| buffer.version() != change.prepared.base || buffer.modified())
    {
        defer_drop(change);
        return Ok(());
    }
    let applied = match cx.edit_with(b, Origin::Provider, Caps::WRITABLE | Caps::NO_UNDO) {
        Ok(mut tx) => change
            .apply(&mut tx)
            .map_err(|err| err.on_stale(|| CmdError::user("The base changed while it was read"))),
        Err(err) => {
            defer_drop(change);
            Err(CmdError::user(err.to_string()))
        }
    };
    crate::edit::commit::commit_buffer(cx, b);
    applied?;
    if let Some(buffer) = cx.editor().buffers.get_mut(b) {
        buffer.set_unmodified();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checking_and_staging_use_one_literal_file_name() {
        let file = Path::new("src/a[1]");
        assert_eq!(
            file_args(&["ls-files", "-u"], file).unwrap(),
            ["--literal-pathspecs", "ls-files", "-u", "--", "a[1]"]
        );
        assert_eq!(
            file_args(&["add"], file).unwrap(),
            ["--literal-pathspecs", "add", "--", "a[1]"]
        );
    }

    #[test]
    fn git_objects_name_the_file_beside_the_command() {
        let file = Path::new("/work/src/main.rs");
        assert_eq!(
            Base::head()
                .object(file)
                .as_deref()
                .and_then(std::ffi::OsStr::to_str),
            Some("HEAD:./main.rs")
        );
        assert_eq!(
            Base::Index
                .object(file)
                .as_deref()
                .and_then(std::ffi::OsStr::to_str),
            Some(":./main.rs")
        );
        assert_eq!(Base::Buffer(BufferId::default()).object(file), None);
        assert_eq!(Base::Index.tag(), "index");
        assert_eq!(
            Base::Stage(Stage::Ours)
                .object(file)
                .as_deref()
                .and_then(std::ffi::OsStr::to_str),
            Some(":2:./main.rs")
        );
        assert_eq!(
            Base::Stage(Stage::Theirs)
                .object(file)
                .as_deref()
                .and_then(std::ffi::OsStr::to_str),
            Some(":3:./main.rs")
        );
        assert_eq!(
            Base::Stage(Stage::Base)
                .object(file)
                .as_deref()
                .and_then(std::ffi::OsStr::to_str),
            Some(":1:./main.rs")
        );
    }
}
