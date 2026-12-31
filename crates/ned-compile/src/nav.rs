// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Compilation and grep navigation. Check the host before probing a file because even
//! a metadata lookup can open a remote connection.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, CancelToken, ItemKey};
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

/// Check unopened files first or a stale message could open a new empty buffer.
async fn check_file(core: &AsyncCx, buf: BufferId, item: ItemKey) -> CmdResult {
    let found = core.read(|r| {
        let ed = r.editor();
        file_of(ed, buf, item).map(|found| (found, is_export(ed, buf)))
    })?;
    let Some(((path, dir), exported)) = found else {
        return Ok(());
    };
    // Exports already target the host the user chose for the search.
    if !exported {
        link::check_host(core, &path, &[&dir]).await?;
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
    let path = normalize(&resolve_path(&list.dir, path));
    ed.buffers
        .visiting(&path)
        .is_none()
        .then(|| (path, list.dir.clone()))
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
    fn the_file_check_expands_home_and_resolves_parent_directories() {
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
            let (path, dir) = file_of(ed, b, key).unwrap();
            assert_eq!(path, resolve_path(&dir, "~/src/a.c".as_ref()));
            ed.buffers.get_mut(b).unwrap().file = Some(ned_core::files::FileBinding {
                path,
                ..Default::default()
            });
            assert!(file_of(ed, b, key).is_none());
        });
    }
}
