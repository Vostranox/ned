// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Compilation and grep navigation. Check the host before probing a file because even
//! a metadata lookup can open a remote connection.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, ItemKey};
use ned_core::command::args::cancellable;
use ned_core::command::{CommandDef, Handler, Invocation, StaticPlace};
use ned_core::editor::Editor;
use ned_core::files::visit::resolve_path;
use ned_core::link;
use ned_core::list::{self, FileRef, ListBehavior, LocusWords, Target, Visit, target};
use ned_core::project::root::normalize;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::view;
use ned_core::{AsyncCx, CmdError, CmdResult, Cx};
use ned_display::MouseButton;

use crate::buffer::{self, COMPILATION_MODE, MESSAGE_FACE, Status};
use crate::grep::export::is_export;

pub(crate) struct Compilation;

struct Preview(CancelToken);

impl ListBehavior for Compilation {
    fn visit(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        item: ItemKey,
        how: Visit,
    ) -> LocalBoxFuture<'static, CmdResult> {
        Box::pin(async move {
            // Another navigation can finish while the first is still checking a remote file.
            let stop = cx.update(|cx| {
                let list = cx.editor().buffers.get_mut(buf)?;
                if let Some(previous) = list.ext.remove::<Preview>() {
                    previous.0.cancel();
                }
                (how == Visit::Preview).then(|| {
                    let token = CancelToken::detached();
                    list.ext.insert(Preview(token.clone()));
                    token
                })
            })?;
            let visit = async {
                check_file(&cx, buf, item).await?;
                target::visit_target(&cx, buf, item, how).await
            };
            let Some(stop) = stop else { return visit.await };
            tokio::select! {
                biased;
                () = stop.cancelled() => Err(CmdError::Cancelled),
                result = visit => result,
            }
        })
    }

    fn locus_words(&self, ed: &Editor, buf: BufferId) -> Option<LocusWords> {
        let mode = ed.buffers.get(buf)?.major;
        let noun = if buffer::derives_from(ed, mode, crate::grep::RESULTS_MODE) {
            "grep hit"
        } else {
            "error"
        };
        let output = buffer::output(ed, buf);
        Some(LocusWords {
            noun,
            growing: output.is_some_and(|out| out.status == Status::Running),
            boundary_note: output
                .is_some_and(|out| out.trimmed_messages)
                .then_some("Older output was cut (compile.max_buffer_bytes)"),
        })
    }

    fn click(
        &self,
        cx: AsyncCx,
        buf: BufferId,
        item: ItemKey,
        button: MouseButton,
        clicks: u8,
    ) -> LocalBoxFuture<'static, Result<bool, CmdError>> {
        Box::pin(click(cx, buf, item, button, clicks))
    }

    fn whole_lines(&self) -> bool {
        true
    }

    fn hover_face(&self) -> &'static str {
        MESSAGE_FACE
    }
}

async fn click(
    core: AsyncCx,
    buf: BufferId,
    item: ItemKey,
    button: MouseButton,
    clicks: u8,
) -> Result<bool, CmdError> {
    let how = match (button, clicks) {
        (MouseButton::Left, 1) => Visit::Preview,
        (MouseButton::Left, 2) => Visit::Other,
        _ => return Ok(false),
    };
    let view = core.read(|r| target::selected_window(r.editor()))?;
    let Some(view) = view else {
        return Ok(false);
    };
    list::grammar::visit_key(&core, view, buf, item, how).await?;
    Ok(true)
}

/// Navigation and editable results must agree on the file. A parent component
/// after a symlink can reach a different directory from the lexical path.
pub(crate) async fn checked_path(
    core: &AsyncCx,
    original: &Path,
    shown: &str,
    cancel: &CancelToken,
) -> Result<PathBuf, CmdError> {
    let path = normalize(original);
    if path != original {
        let vfs = &core.services().vfs;
        let (a, b) = cancellable(
            cancel,
            futures_util::future::join(vfs.canonicalize(original), vfs.canonicalize(&path)),
        )
        .await?;
        if !matches!((a, b), (Ok(a), Ok(b)) if a == b) {
            return Err(CmdError::user(format!(
                "{shown} does not resolve to the normalized file"
            )));
        }
    }
    Ok(path)
}

/// Check unopened files first or a stale message could open a new empty buffer.
async fn check_file(core: &AsyncCx, buf: BufferId, item: ItemKey) -> CmdResult {
    let found = core.read(|r| {
        let ed = r.editor();
        file_of(ed, buf, item).map(|found| (found, is_export(ed, buf)))
    })?;
    let Some(((original, dir), exported)) = found else {
        return Ok(());
    };
    // Exports already target the host the user chose for the search.
    if !exported {
        link::check_host(core, &original, &[&dir]).await?;
    }
    let cancel = core
        .invocation()
        .map_or_else(CancelToken::detached, |inv| inv.cancel);
    let path = checked_path(core, &original, &original.to_string_lossy(), &cancel).await?;
    if path != original && core.read(|r| r.editor().buffers.visiting(&path).is_some())? {
        return Ok(());
    }
    let vfs = Arc::clone(&core.services().vfs);
    match vfs.stat(&path).await {
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            Err(CmdError::user(format!("Cannot find file {}", path.display())))
        }
        Err(err) => Err(CmdError::UserLiteral(
            format!("Cannot open {}: {err}", path.display()).into(),
        )),
    }
}

fn file_of(ed: &Editor, buf: BufferId, item: ItemKey) -> Option<(PathBuf, PathBuf)> {
    let list = ed.buffers.get(buf)?;
    let Some(Target::Location {
        file: FileRef::Path(path),
        ..
    }) = &list.items.get(item)?.target
    else {
        return None;
    };
    let original = resolve_path(&list.dir, path);
    if !original
        .components()
        .any(|part| part == std::path::Component::ParentDir)
        && ed.buffers.visiting(&original).is_some()
    {
        return None;
    }
    Some((original, list.dir.clone()))
}

fn move_messages(cx: &mut Cx<'_>, inv: &Invocation, n: i64) -> CmdResult {
    let ed = cx.editor();
    let buf = view::flushed_buffer_of(ed, inv.view)?;
    let head = ed.views.get(inv.view).map_or(0, |v| v.sels.primary().head);
    let key = list::locus::step_from_point(ed, buf, inv.view, head, n)?;
    list::grammar::goto_item(cx, inv.view, buf, key);
    Ok(())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let mode = ned_core::mode::named(reg.editor(), COMPILATION_MODE)
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the compile-output mode is not defined")))?;
    list::define_behavior(reg, mode, Rc::new(Compilation));
    reg.command(CommandDef::at(
        StaticPlace::Modes(&["compile-output"]),
        "compile.next_message",
        "In a compilation buffer (`compile.project`): move to the next message without showing its source.",
        Handler::Sync(|cx, inv, _| move_messages(cx, inv, inv.prefix.numeric())),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::Modes(&["compile-output"]),
        "compile.previous_message",
        "In a compilation buffer (`compile.project`): move to the previous message without showing its \
         source.",
        Handler::Sync(|cx, inv, _| move_messages(cx, inv, -inv.prefix.numeric())),
    ))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slow_preview_cannot_replace_a_newer_one() {
        use ned_base::Prio;
        use ned_core::buffer::BufferSpec;
        use ned_text::Text;

        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        h.fixture().write("slow.h", "header\n").unwrap();
        let slow = h.path("slow.h");
        let (buf, source, first, last) = h.update(|cx| {
            let ed = cx.editor();
            let buf = ed.buffers.by_name("scratch").unwrap();
            let source = ed.create_buffer(BufferSpec::scratch("fast.c").with_text(Text::from("one\ntwo\n")));
            let items = &mut ed.buffers.get_mut(buf).unwrap().items;
            let mut row = |file, byte| {
                let item = list::Item::new(list::ItemKind::File).with_target(Target::Location {
                    file,
                    at: list::LocPos::Byte(byte),
                    end: None,
                });
                items.push(0..0, item)
            };
            (
                buf,
                source,
                row(FileRef::Path(slow), 0),
                row(FileRef::Buffer(source), 4),
            )
        });
        h.run("preview", move |core| async move {
            let budget = core.services().cpu.budget();
            let held: Vec<_> = std::iter::from_fn(|| budget.try_acquire(Prio::Interactive)).collect();
            let mut older = Compilation.visit(core.clone(), buf, first, Visit::Preview);
            assert!(futures_util::poll!(older.as_mut()).is_pending());
            Compilation
                .visit(core.clone(), buf, last, Visit::Preview)
                .await
                .unwrap();
            drop(held);
            assert!(matches!(older.await, Err(CmdError::Cancelled)));
            core.read(|r| {
                let ed = r.editor();
                let view = target::shown(ed, source).unwrap();
                assert_eq!(ed.views[view].sels.primary().head, 4);
            })
            .unwrap();
        })
        .unwrap();
    }

    #[test]
    fn the_file_check_keeps_parent_directories_even_for_an_open_file() {
        let mut h = ned_app::headless::Harness::new(Default::default()).unwrap();
        h.update(|cx| {
            let ed = cx.editor();
            let b = ed.buffers.by_name("scratch").unwrap();
            let item = list::Item::new(list::ItemKind::File).with_target(Target::Location {
                file: FileRef::Path("~/build/../src/a.c".into()),
                at: list::LocPos::Byte(0),
                end: None,
            });
            let key = ed.buffers.get_mut(b).unwrap().items.push(0..0, item);
            let (original, dir) = file_of(ed, b, key).unwrap();
            assert_eq!(original, resolve_path(&dir, "~/build/../src/a.c".as_ref()));
            let path = normalize(&original);
            assert_eq!(path, resolve_path(&dir, "~/src/a.c".as_ref()));
            ed.buffers.get_mut(b).unwrap().file = Some(ned_core::files::FileBinding {
                path,
                ..Default::default()
            });
            assert_eq!(file_of(ed, b, key).unwrap().0, original);
        });
    }
}
