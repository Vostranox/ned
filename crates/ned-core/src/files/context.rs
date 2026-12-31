// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Look up EditorConfig and the project root while loading text. Apply options after mode
//! setup and before globalized minors, or on arrival if text came first. A late project
//! can change mode detection through `mode.files`.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use futures_util::future::{LocalBoxFuture, join};
use ned_base::{BufferId, CancelToken, Version, ViewId};

use super::encoding::{ENCODING, EOL, FileForm, new_file_meta};
use super::sync;
use crate::buffer::{Buffer, BufferFlags, BufferKind, BufferProps, BufferSpec};
use crate::command::CmdError;
use crate::command::args::cancellable;
use crate::cx::{AsyncCx, Cx};
use crate::edit::commit::commit_buffer;
use crate::editor::Editor;
use crate::mode::activate::{self, FileOptions, file_options};
use crate::option::editorconfig::{self, EDITORCONFIG, EditorConfigValues};
use crate::option::{OptScope, opt, store};
use crate::project::root::{cached_root, find_root};
use crate::project::{ProjectRoot, config};
use crate::registry::{RegisterError, Registrar};
use crate::runtime::TaskScope;
use crate::runtime::waits::EntryGuard;
use crate::value::{Handle, Value};

crate::declare_options! {
    /// Start with an untitled file instead of scratch. Also used after closing the last document.
    pub START_UNTITLED: bool = "files.start_untitled", default false, scopes GLOBAL, apply start_untitled;
}

pub fn untitled(ed: &mut Editor, dir: PathBuf) -> BufferId {
    let buffer = ed.create_buffer(
        BufferSpec::new("Untitled", BufferKind::File)
            .in_dir(dir)
            .with_flags(BufferFlags::UNTITLED),
    );
    new_file_meta_of(ed, buffer);
    buffer
}

struct InitialDocument(BufferId);

pub(crate) fn empty_document(ed: &mut Editor, dir: PathBuf) -> BufferId {
    if opt(ed, START_UNTITLED, BufferId::default(), ViewId::default()) {
        untitled(ed, dir)
    } else {
        ed.create_buffer(BufferSpec::scratch("scratch").in_dir(dir))
    }
}

pub(crate) fn initial_document(ed: &mut Editor, dir: PathBuf) -> BufferId {
    let id = empty_document(ed, dir);
    ed.ext.insert(InitialDocument(id));
    id
}

/// Configuration runs after the first frame exists. Replace its original document only
/// while it is untouched and visible.
fn start_untitled(cx: &mut Cx<'_>, _: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    let Some(&InitialDocument(id)) = ed.ext.get::<InitialDocument>() else {
        return Ok(Value::Nil);
    };
    let Some(view) = ed.view_showing(id) else {
        return Ok(Value::Nil);
    };
    ed.flush(id);
    let file = opt(ed, START_UNTITLED, id, view);
    if let Some(b) = ed.buffers.get_mut(id)
        && b.version() == ned_base::Version::ZERO
        && b.file.is_none()
        && b.text().is_empty()
        && (b.kind == BufferKind::Scratch || b.flags.contains(BufferFlags::UNTITLED))
    {
        b.kind = if file {
            BufferKind::File
        } else {
            BufferKind::Scratch
        };
        b.props = BufferProps::of(b.kind);
        b.flags.set(BufferFlags::UNTITLED, file);
        ed.buffers.rename(id, if file { "Untitled" } else { "scratch" });
        new_file_meta_of(ed, id);
    }
    Ok(Value::Nil)
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FileContext {
    pub editorconfig: Option<EditorConfigValues>,
    pub project: Option<ProjectRoot>,
}

pub fn context(ed: &Editor, buffer: BufferId) -> Option<&FileContext> {
    ed.buffers.get(buffer)?.ext.get::<FileContext>()
}

/// A separate token lets the lookup outlive the visit command. Dropping `Running` cancels it.
struct Running(CancelToken);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub(crate) fn start(cx: &mut Cx<'_>, buffer: BufferId, path: &Path) {
    let Some(b) = cx.editor().buffers.get_mut(buffer) else {
        return;
    };
    let cancel = CancelToken::detached();
    b.ext.insert(Running(cancel.clone()));
    // Track the first published root while EditorConfig is still reading.
    // A server or project tree can already be using that first answer.
    crate::project::root::track(cx, buffer);
    let path = path.to_path_buf();
    cx.spawn(
        TaskScope::Detached,
        "file context",
        move |core| -> LocalBoxFuture<'static, ()> {
            Box::pin(async move {
                let lookup = compute(&core, Some(buffer), &path, &cancel);
                if let Ok(Ok(context)) = cancellable(&cancel, lookup).await {
                    let _ = core.update(|cx| land(cx, buffer, &cancel, context));
                }
            })
        },
    );
}

fn editorconfig_enabled(ed: &Editor, project: Option<&ProjectRoot>) -> bool {
    let scope = project.map_or(OptScope::Global, |p| OptScope::Project(p.dir.clone()));
    ed.reg
        .options
        .id(EDITORCONFIG.name)
        .map_or_else(EDITORCONFIG.default, |id| {
            matches!(store::effective(ed, id, &scope), Value::Bool(true))
        })
}

async fn compute(
    core: &AsyncCx,
    visit: Option<BufferId>,
    path: &Path,
    cancel: &CancelToken,
) -> Result<FileContext, CmdError> {
    let lookup = async {
        match editorconfig::for_file(core, cancel, path.to_owned()).await {
            Ok(values) => Some(values),
            Err(err) => core
                .update(|cx| {
                    let line = format!("EditorConfig of {}: {err}", super::visit::shown(path));
                    cx.editor().messages.push(line);
                    // A failed refresh says nothing about whether the old rules still apply.
                    let b = cx.editor().buffers.get(visit?)?;
                    b.file.as_ref().filter(|file| file.path == path)?;
                    b.ext.get::<FileContext>()?.editorconfig.clone()
                })
                .ok()
                .flatten(),
        }
    };
    let project = async {
        let Some(dir) = path.parent() else {
            return Ok(None);
        };
        let project = match find_root(core, dir).await {
            Ok(root) => root,
            Err(_) if visit.is_some() => core.read(|r| cached_root(r.editor(), dir).flatten())?,
            Err(err) => return Err(err),
        };
        if visit.is_none()
            && let Some(root) = &project
            && !core.read(|r| {
                let ed = r.editor();
                config::files(ed, &root.dir).is_some_and(|files| config::is_current(ed, &files))
            })?
        {
            // Read trusted settings before checking the destination's EditorConfig policy.
            config::read(core, &root.dir).await?;
        }
        Ok(project)
    };
    // Visits can start both reads together. Save As has no binding at the destination yet.
    let read_during_visit = visit.is_some_and(|buffer| {
        core.read(|r| opt(r.editor(), EDITORCONFIG, buffer, ViewId::default()))
            .unwrap_or(false)
    });
    let (editorconfig, project) = if read_during_visit {
        let (values, root) = join(lookup, project).await;
        (values, root?)
    } else {
        let project = project.await?;
        let wanted = core
            .read(|r| editorconfig_enabled(r.editor(), project.as_ref()))
            .unwrap_or(false);
        (if wanted { lookup.await } else { None }, project)
    };
    Ok(FileContext {
        editorconfig,
        project,
    })
}

/// Pre-save edits belong to a private rope until publication. The source
/// stays available for typing and keeps its binding, mode and undo history.
pub(super) struct Stage {
    pub buffer: BufferId,
    /// Typing can advance the version, but a reload or rename invalidates the copy.
    pub source: Option<PathBuf>,
    pub generation: Option<u64>,
    pub version: Version,
    pub text: ned_text::Text,
    pub before: FileForm,
    _cleanup: EntryGuard,
}

pub(crate) struct SaveSource(pub BufferId, PathBuf);

/// Pre-save hooks need the destination even though the stage owns no file.
pub fn save_path(buffer: &Buffer) -> Option<&Path> {
    buffer
        .ext
        .get::<SaveSource>()
        .map(|stage| stage.1.as_path())
        .or_else(|| buffer.file.as_ref().map(|file| file.path.as_path()))
}

pub(super) async fn for_save_as(
    core: &AsyncCx,
    buffer: BufferId,
    path: &Path,
    for_close: bool,
    cancel: &CancelToken,
) -> Result<Stage, CmdError> {
    let destination = cancellable(cancel, compute(core, None, path, cancel)).await??;
    cancel.check()?;
    core.update(|cx| {
        commit_buffer(cx, buffer);
        let ed = cx.editor();
        ed.flush(buffer);
        let b = ed.buffers.get(buffer).ok_or(CmdError::Cancelled)?;
        // The user can browse history while choosing a name or waiting for settings.
        if for_close {
            super::save::check_close_draft(b)?;
        }
        let (version, before, text) = (b.version(), b.form(), b.text().clone());
        let source = b.file.as_ref().map(|file| file.path.clone());
        let generation = b.ext.get::<sync::FileSync>().map(|s| s.generation);
        // A named file already got its encoding and line endings from the visit.
        let defaults = b.file.is_none() && takes_defaults(b);
        let (major, minors, options, spans) = (b.major, b.minors.clone(), b.opts.clone(), b.spans.clone());
        let mut spec = BufferSpec::new(&crate::buffer::name::file_name(path), BufferKind::File)
            .internal("save")
            .in_dir(super::visit::visit_dir(path))
            .with_flags(b.flags & (BufferFlags::READ_ONLY | BufferFlags::SECRET))
            .with_text(text.clone());
        spec.history = ned_text::HistoryPolicy::None;
        let stage = ed.create_buffer(spec);
        let copy = ed.buffers.get_mut(stage).ok_or(CmdError::Cancelled)?;
        copy.major = major;
        copy.minors = minors;
        copy.opts = options;
        copy.spans = spans;
        copy.form = before;
        copy.ext.insert(SaveSource(buffer, path.to_path_buf()));
        copy.ext.insert(destination);
        activate::stage_save_as(ed, buffer, stage, path);
        apply_options(cx, stage);
        if defaults {
            apply_new_file_meta(cx.editor(), stage);
        }
        Ok(Stage {
            buffer: stage,
            source,
            generation,
            version,
            text,
            before,
            _cleanup: EntryGuard::new(cx, move |cx| cx.editor().kill_buffer(stage)),
        })
    })?
}

/// Retire the old lookup in the same update that changes the visited name.
pub(super) fn bind_saved(cx: &mut Cx<'_>, buffer: BufferId, destination: FileContext) {
    stop(cx.editor(), buffer);
    if let Some(b) = cx.editor().buffers.get_mut(buffer) {
        b.ext.insert(destination);
        store::invalidate(cx.editor());
        crate::project::root::track(cx, buffer);
        apply_options(cx, buffer);
    }
}

/// Replace the whole scope, including when the destination has no settings.
pub(crate) fn apply_options(cx: &mut Cx<'_>, buffer: BufferId) {
    let ed = cx.editor();
    let Some(b) = ed.buffers.get(buffer) else {
        return;
    };
    let values = b
        .ext
        .get::<FileContext>()
        .filter(|_| opt(ed, EDITORCONFIG, buffer, ViewId::default()))
        .and_then(|c| c.editorconfig.clone())
        .unwrap_or_default();
    editorconfig::apply(cx, buffer, &values);
}

/// An open file may have skipped the lookup, or its .editorconfig may have changed while disabled.
pub(crate) fn editorconfig_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let project = match args.get(2) {
        Some(Value::Map(scope)) => scope.get("project").and_then(Value::as_str),
        _ => None,
    };
    let enabled = matches!(args.first(), Some(Value::Bool(true)));
    let ed = cx.editor();
    let Some(option) = ed.reg.options.id(EDITORCONFIG.name) else {
        return Ok(Value::Nil);
    };
    let files: Vec<_> =
        ed.buffers
            .iter()
            .filter_map(|(id, b)| {
                let file = b.file.as_ref()?;
                if b.is_hex() || b.ext.get::<sync::FileSync>().is_some_and(sync::FileSync::is_raw) {
                    return None;
                }
                let affected = match project {
                    Some(dir) => crate::project::root::lookup(ed, &b.dir)
                        .is_some_and(|p| p.dir.to_string_lossy() == dir),
                    None => matches!(store::origin(ed, option, Some(id), None).1, "global" | "default"),
                };
                affected.then(|| (id, file.path.clone()))
            })
            .collect();
    for (buffer, path) in files {
        if enabled {
            start(cx, buffer, &path);
        } else {
            apply_options(cx, buffer);
            new_file_meta_of(cx.editor(), buffer);
        }
    }
    Ok(Value::Nil)
}

pub(crate) fn stop(ed: &mut Editor, buffer: BufferId) {
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.ext.remove::<Running>();
    }
}

/// Once the first chunk arrives, mode setup may already have passed the file options step.
fn land(cx: &mut Cx<'_>, buffer: BufferId, cancel: &CancelToken, context: FileContext) {
    if !cx
        .editor()
        .buffers
        .get(buffer)
        .and_then(|b| b.ext.get::<Running>())
        .is_some_and(|running| running.0.same(cancel))
    {
        return;
    }
    let late = super::visit::text_in(cx.editor(), buffer);
    let Some(b) = cx.editor().buffers.get_mut(buffer) else {
        return;
    };
    b.ext.remove::<Running>();
    b.ext.insert(context);
    // EditorConfig can finish after another walk has already changed the project.
    crate::project::root::track(cx, buffer);
    if !late {
        return;
    }
    apply_options(cx, buffer);
    new_file_meta_of(cx.editor(), buffer);
    activate::project_known(cx, buffer);
}

/// Mode detection is provisional until the root lookup and any project configuration finish.
pub(crate) fn project_settled(ed: &Editor, buffer: BufferId) -> bool {
    match context(ed, buffer) {
        None => false,
        Some(FileContext { project: None, .. }) => true,
        Some(FileContext {
            project: Some(root), ..
        }) => config::files(ed, &root.dir).is_some(),
    }
}

/// Typing in a new file leaves its format undecided. Keep explicit and recovered settings.
pub(crate) fn takes_defaults(b: &Buffer) -> bool {
    if b.form().chosen() {
        return false;
    }
    match b.ext.get::<sync::FileSync>() {
        Some(sync) => !sync.seen_on_disk && !sync.is_raw() && !sync.meta_changed,
        None => {
            b.flags.contains(BufferFlags::UNTITLED) || (b.kind == BufferKind::Scratch && b.file.is_none())
        }
    }
}

async fn wait_for_lookup(
    core: &AsyncCx,
    buffer: BufferId,
    visited: bool,
    cancel: &CancelToken,
) -> Result<(), CmdError> {
    while let Some(pending) = core.read(|r| {
        let b = r.editor().buffers.get(buffer).ok_or(CmdError::Cancelled)?;
        let lookup = b.ext.get::<Running>().filter(|_| visited || takes_defaults(b));
        Ok::<_, CmdError>(lookup.map(|task| task.0.clone()))
    })?? {
        cancellable(cancel, pending.cancelled()).await?;
    }
    Ok(())
}

/// A normal save needs the visit's options for its hooks. Save As uses the destination's
/// options but keeps the source's file format, which can still be undecided for a new file.
pub(super) async fn wait_for_defaults(
    core: &AsyncCx,
    buffer: BufferId,
    visited: bool,
    cancel: &CancelToken,
) -> Result<(), CmdError> {
    wait_for_lookup(core, buffer, visited, cancel).await?;
    let project = core.read(|r| {
        let ed = r.editor();
        let b = ed.buffers.get(buffer)?;
        if (!visited && !takes_defaults(b)) || project_settled(ed, buffer) {
            return None;
        }
        Some(context(ed, buffer)?.project.as_ref()?.dir.clone())
    })?;
    if let Some(root) = project {
        // The project reader reports I/O failures. An unreadable project must still allow saving.
        if let Err(err @ (CmdError::Cancelled | CmdError::Quit)) =
            cancellable(cancel, config::read(core, &root)).await?
        {
            return Err(err);
        }
        // The project's settings may have just enabled EditorConfig for this file.
        wait_for_lookup(core, buffer, visited, cancel).await?;
    }
    Ok(())
}

pub(super) fn format_changed(cx: &mut Cx<'_>, args: &[Value]) -> Result<Value, CmdError> {
    let ed = cx.editor();
    if let Some(Value::Map(scope)) = args.get(2)
        && let Some(Value::Handle(Handle::Buffer(b))) = scope.get("buffer")
    {
        new_file_meta_of(ed, *b);
    } else {
        // A mode, project or global setting can affect several new files.
        let new: Vec<_> = ed
            .buffers
            .iter()
            .filter(|(_, b)| takes_defaults(b))
            .map(|(id, _)| id)
            .collect();
        for buffer in new {
            new_file_meta_of(ed, buffer);
        }
    }
    Ok(Value::Nil)
}

pub fn new_file_meta_of(ed: &mut Editor, buffer: BufferId) {
    ed.flush(buffer);
    if !ed.buffers.get(buffer).is_some_and(takes_defaults) {
        return;
    }
    apply_new_file_meta(ed, buffer);
}

fn apply_new_file_meta(ed: &mut Editor, buffer: BufferId) {
    let encoding = opt(ed, ENCODING, buffer, ViewId::default());
    let eol = opt(ed, EOL, buffer, ViewId::default());
    let meta = new_file_meta(&encoding, &eol);
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.form = b.form().draft(meta);
    }
    if let Some(sync) = sync::sync_mut(ed, buffer) {
        sync.disk = meta.into();
    }
}

struct ContextOptions;

impl FileOptions for ContextOptions {
    fn apply(&self, cx: &mut Cx<'_>, buffer: BufferId) {
        apply_options(cx, buffer);
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    file_options(reg, Rc::new(ContextOptions));
    install_options(reg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saving_an_existing_file_waits_for_its_options() {
        crate::files::visit::tests::with_file("save-context", async |t, b, _, cancel| {
            t.update(|cx| {
                let buf = cx.editor().buffers.get_mut(b).unwrap();
                assert!(!takes_defaults(buf));
                buf.ext.insert(Running(CancelToken::detached()));
            });
            let mut wait = std::pin::pin!(wait_for_defaults(&t.core, b, true, cancel));
            assert!(futures_util::poll!(&mut wait).is_pending());
            t.update(|cx| stop(cx.editor(), b));
            wait.await.unwrap();
        });
    }

    #[test]
    fn a_save_stage_keeps_the_destination_when_the_buffer_name_is_taken() {
        crate::files::visit::tests::with_file("save-as-name", async |t, b, path, cancel| {
            let dir = path.with_file_name("other");
            t.core.services().vfs.create_dir_all(&dir).await.unwrap();
            let copy = dir.join("file.txt");
            let stage = for_save_as(&t.core, b, &copy, false, cancel).await.unwrap();
            t.read(|ed| {
                let buffer = ed.buffers.get(stage.buffer).unwrap();
                assert_ne!(buffer.name().as_ref(), "file.txt");
                assert_eq!(save_path(buffer), Some(copy.as_path()));
                assert_eq!(ed.buffers.visiting(&copy), None);
            });
        });
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test owns its project and saved file"
    )]
    fn an_immediate_save_as_keeps_the_new_files_source_format() {
        use crate::files::{save, visit};
        use crate::prompt::Asker;

        visit::tests::with_file("save-as-format", async |t, _, path, cancel| {
            let root = path.with_file_name("source");
            std::fs::create_dir_all(root.join(".ned")).unwrap();
            std::fs::write(root.join(".project"), "").unwrap();
            std::fs::write(
                root.join(".ned/project.toml"),
                "format = 1\n[options]\n\"files.eol\" = \"CRLF\"\n\"files.encoding\" = \"UTF-8 with BOM\"\n",
            )
            .unwrap();
            let root = t.core.services().vfs.canonicalize(&root).await.unwrap();
            let option = t.read(|ed| ed.reg.options.id("project.trusted_dirs").unwrap());
            let dirs = Value::List(vec![Value::from(root.to_str().unwrap())].into());
            store::set(&t.core, option, OptScope::Global, dirs).await.unwrap();
            let b = visit::find_noselect(&t.core, &root.join("new.txt"), cancel)
                .await
                .unwrap();
            t.update(|cx| cx.edit(b).unwrap().insert(0, "one\ntwo\n").unwrap());
            let copy = path.with_file_name("copy.txt");
            let asker = t.read(|ed| Asker::focused(ed, cancel.clone())).unwrap();
            let dest = save::write_path(&t.core, b, asker, copy.clone()).unwrap();
            assert!(t.read(|ed| config::files(ed, &root).is_none()));
            save::save_as(&t.core, b, dest, cancel).await.unwrap();
            assert_eq!(std::fs::read(copy).unwrap(), b"\xef\xbb\xbfone\r\ntwo\r\n");
        });
    }

    #[test]
    fn save_as_restores_the_source_on_cancel_and_ignores_its_late_lookup_on_success() {
        use crate::files::{save, visit};
        use crate::option::TAB_WIDTH;
        use crate::prompt::Asker;

        visit::tests::with_file("save-as-context", async |t, b, path, cancel| {
            let source = |width| FileContext {
                editorconfig: Some(EditorConfigValues {
                    values: vec![("editing.tab_width".into(), editorconfig::Setting::Count(width))],
                    ..EditorConfigValues::default()
                }),
                project: None,
            };
            let pending = CancelToken::detached();
            t.update(|cx| {
                let buf = cx.editor().buffers.get_mut(b).unwrap();
                buf.ext.insert(Running(pending.clone()));
                buf.ext.insert(source(17));
                apply_options(cx, b);
            });
            let width = || t.read(|ed| opt(ed, TAB_WIDTH, b, ViewId::default()));
            assert_eq!(width(), 17);
            let copy = path.with_file_name("copy.txt");
            let guard = for_save_as(&t.core, b, &copy, false, cancel).await.unwrap();
            let destination_width = t.read(|ed| opt(ed, TAB_WIDTH, guard.buffer, ViewId::default()));
            assert_ne!(destination_width, 17);
            assert_eq!(width(), 17);
            t.update(|cx| land(cx, b, &pending, source(19)));
            assert_eq!(width(), 19);
            let stage = guard.buffer;
            drop(guard);
            assert!(t.read(|ed| ed.buffers.get(stage).is_none()));
            assert_eq!(width(), 19);

            let late = CancelToken::detached();
            t.update(|cx| {
                cx.editor()
                    .buffers
                    .get_mut(b)
                    .unwrap()
                    .ext
                    .insert(Running(late.clone()));
            });
            let asker = t.read(|ed| Asker::focused(ed, cancel.clone())).unwrap();
            let dest = save::write_path(&t.core, b, asker, copy).unwrap();
            save::save_as(&t.core, b, dest, cancel).await.unwrap();
            assert!(late.is_cancelled());
            t.update(|cx| land(cx, b, &late, source(23)));
            assert_eq!(width(), destination_width);
        });
    }
}
