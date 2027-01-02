// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_core::buffer::{BufferKind, BufferSpec, kind};
use ned_core::command::dispatch::run_nested;
use ned_core::command::{
    ArgSpec, ArgValue, Args, CmdError, CmdFlags, CmdResult, CommandDef, Handler, Invocation,
};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::event::EventKind;
use ned_core::files::{location, save, visit};
use ned_core::kill::{KillEntry, kill_new};
use ned_core::list::{Visit, target};
use ned_core::project::root::find_root;
use ned_core::prompt::Asker;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::runtime::waits::EntryGuard;
use ned_core::view::{DisplayAction, DisplayParams, display_unselected};
use ned_platform::path::{Style, shown_in, shown_trimmed_in};

/// On failure or cancellation, restore the old buffer only if the window still shows this visit.
/// Loads before splitting so a failed or cancelled visit leaves the layout alone.
fn find(
    core: AsyncCx,
    inv: Invocation,
    args: Args,
    destination: Visit,
    read_only: bool,
) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let Some(ArgValue::Path(path)) = args.get(0) else {
            return Err(CmdError::user("No file name"));
        };
        let path = absolute(&core, &inv, path)?;
        if destination == Visit::Here && !read_only {
            visit::find_named(&core, inv.view, &path, &inv.cancel).await?;
        } else {
            let _activity = ned_core::redisplay::modeline::RunningActivity::begin(
                &core,
                "visit",
                format!("Opening {}", visit::abbreviate(&path)),
            )?;
            let (path, at) = location::resolve(&core, &path, &inv.cancel).await?;
            let buffer = if read_only || at.is_some() {
                visit::find_existing(&core, path, &inv.cancel).await?
            } else {
                visit::find_noselect(&core, path, &inv.cancel).await?
            };
            if at.is_some() {
                visit::wait_loaded(&core, buffer, &inv.cancel).await?;
            }
            inv.cancel.check()?;
            core.update(|cx| {
                let view = if destination == Visit::Here {
                    let ed = cx.editor();
                    crate::stale::check_view(ed, &inv)?;
                    let view = ned_core::view::side::rerouted(ed, inv.view, buffer).unwrap_or(inv.view);
                    ed.show_buffer(view, buffer)
                } else if target::selected_window(cx.editor()) == Some(inv.view) {
                    target::show(cx, buffer, destination)?
                } else {
                    // The user moved on. Follow the original window to its tab, if it still exists.
                    display_unselected(cx, inv.view, buffer, DisplayAction::Other, DisplayParams::PLAIN)
                        .ok_or(CmdError::Cancelled)?
                };
                if let Some(at) = at {
                    location::apply(at, cx.editor(), view, buffer);
                }
                if read_only && let Some(b) = cx.editor().buffers.get_mut(buffer) {
                    b.set_read_only(true);
                }
                Ok::<_, CmdError>(())
            })??;
        }
        Ok(())
    })
}

pub(crate) fn absolute(core: &AsyncCx, inv: &Invocation, path: &Path) -> Result<PathBuf, CmdError> {
    let dir = core.read(|r| inv.directory(r.editor()))?;
    Ok(visit::resolve_path(&dir.unwrap_or_default(), path))
}

fn save_buffer(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        if inv.prompt.is_some() && core.read(|r| save::at_save_prompt(r.editor(), &inv))? {
            return Ok(());
        }
        if core.read(|r| r.editor().buffers.get(inv.buffer).is_some_and(|b| b.is_hex()))? {
            return crate::hex::save(core, inv, None).await;
        }
        save::save_interactive(&core, inv.buffer, Asker::of(&inv)).await?;
        Ok(())
    })
}

/// Starts a distinct document without claiming a path until its first save.
fn new_file(cx: &mut Cx<'_>, inv: &Invocation, _: &Args) -> CmdResult {
    let ed = cx.editor();
    let dir = inv.directory(ed).unwrap_or_default();
    let buffer = ned_core::files::context::untitled(ed, dir);
    ed.show_buffer(inv.view, buffer);
    cx.emit(EventKind::BufferCreated, Some(buffer), Vec::new());
    Ok(())
}

/// Writing under a new name must save even an unmodified buffer.
fn write(core: AsyncCx, inv: Invocation, args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let Some(ArgValue::Path(path)) = args.get(0) else {
            return Err(CmdError::user("No file name"));
        };
        if let Some(to) = core.read(|r| crate::hex::write_path(r.editor(), inv.buffer, path))? {
            return crate::hex::save(core, inv, Some(to)).await;
        }
        let destination = save::write_path(&core, inv.buffer, Asker::of(&inv), path.clone())?;
        let (source, _cleanup) = core.update(|cx| {
            let ed = cx.editor();
            ed.flush(inv.buffer);
            let Some(b) = ed.buffers.get(inv.buffer).filter(|b| {
                b.kind == BufferKind::Special && b.props.kind.as_ref() == kind::AGENT && !b.is_decrypted()
            }) else {
                return (inv.buffer, None);
            };
            // Save As rebinds its source and replaces its modes. Keep the live thread independent.
            let spec = BufferSpec::scratch("conversation")
                .internal("save")
                .in_dir(b.dir.clone())
                .with_text(b.text().clone());
            let copy = ed.create_buffer(spec);
            let cleanup = EntryGuard::new(cx, move |cx| visit::close_unused(cx.editor(), copy));
            (copy, Some(cleanup))
        })?;
        save::save_as(&core, source, destination, &inv.cancel).await?;
        Ok(())
    })
}

fn find_root_dir(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move {
        let (dir, find) = core.read(|r| {
            let ed = r.editor();
            let dir = inv.directory(ed).unwrap_or_default();
            (dir, ed.reg.commands.id("file.find"))
        })?;
        let find = find.ok_or_else(|| CmdError::user("file.find is not defined"))?;
        let root = find_root(&core, &dir).await?.map_or(dir, |root| root.dir);
        let args = Args(std::iter::once(ArgValue::Path(root)).collect());
        run_nested(&core, &inv, find, inv.origin, Some(args)).await
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Copied {
    Name,
    /// The file's directory (or the buffer's), without a trailing slash except at a root.
    Dir,
    /// The file's full path (or the buffer's directory).
    Full,
}

fn copied_text(
    what: Copied,
    buffer: &str,
    file: Option<&Path>,
    dir: &Path,
    style: Style,
) -> (String, &'static str) {
    let trimmed = |p: &Path| shown_trimmed_in(&p.to_string_lossy(), style);
    match (what, file) {
        (Copied::Name, Some(file)) => (
            file.file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
            "Copied",
        ),
        (Copied::Name, None) => (buffer.to_owned(), "Copied buffer name"),
        (Copied::Dir, Some(file)) => (file.parent().map_or_else(String::new, trimmed), "Copied"),
        (Copied::Full, Some(file)) => (shown_in(&file.to_string_lossy(), style).into_owned(), "Copied"),
        (Copied::Dir | Copied::Full, None) => (trimmed(dir), "Copied"),
    }
}

fn copy_path(cx: &mut Cx<'_>, inv: &Invocation, what: Copied) -> CmdResult {
    let resolve = inv.prefix.is_given();
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let b = ed
        .buffers
        .get(inv.buffer)
        .ok_or_else(|| CmdError::user("No such buffer"))?;
    let file = b.file.as_ref().map(|f| match (&f.canonical, resolve) {
        (Some(canonical), true) => canonical.as_path(),
        _ => f.path.as_path(),
    });
    let (mut text, verb) = copied_text(
        what,
        b.name(),
        file,
        &inv.directory(ed).unwrap_or_default(),
        Style::HOST,
    );
    if text.is_empty() {
        return Err(CmdError::user("Nothing to copy"));
    }
    if what != Copied::Dir
        && file.is_some()
        && let Some(suffix) = location::selected_suffix(ed, inv.view, inv.buffer)
    {
        text.push_str(&suffix);
    }
    ed.message_literal(format!("{verb} {text}"));
    kill_new(cx, KillEntry::text(text));
    Ok(())
}

fn copy_name(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    copy_path(cx, inv, Copied::Name)
}

fn copy_dir(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    copy_path(cx, inv, Copied::Dir)
}

fn copy_full(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    copy_path(cx, inv, Copied::Full)
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let file = |prompt: &str, must_exist| ArgSpec::VisitFile {
        prompt: Arc::from(prompt),
        must_exist,
    };
    reg.command(CommandDef::anywhere(
        "file.new",
        "Open a new untitled document in this window. Its first save asks for a file name.",
        Handler::Sync(new_file),
    ))?;
    reg.command(
        CommandDef::anywhere(
            "file.find",
            "Visit a file in the current window, creating its buffer if needed.\nUse `PATH:N` for line N, `PATH:N:C` for column C, or `PATH:N-M` to select whole lines.\n\
             Local .gpg files open read-only with GnuPG. Its pinentry program asks for a passphrase if needed.\n\
             On Windows the prompt fetches WSL distribution names as it opens. Type `/wsl:` or \
             `//wsl.localhost/` to choose one.",
            Handler::Async(|core, inv, args| find(core, inv, args, Visit::Here, false)),
        )
        .with_args([file("Find file: ", false)]),
    )?;
    for (name, doc, spec, handler) in [
        (
            "file.find_other_window",
            "Visit a file in another window and select it.",
            file("Find file in other window: ", false),
            Handler::Async(|core, inv, args| find(core, inv, args, Visit::Other, false)),
        ),
        (
            "file.find_directory_other_window",
            "List a directory in another window and select it.",
            ArgSpec::File {
                prompt: Arc::from("Directory in other window: "),
                must_exist: true,
                dir_only: true,
            },
            Handler::Async(|core, inv, args| find(core, inv, args, Visit::Other, false)),
        ),
        (
            "file.find_read_only",
            "Visit a file and make its buffer read-only.",
            file("Find file read-only: ", true),
            Handler::Async(|core, inv, args| find(core, inv, args, Visit::Here, true)),
        ),
        (
            "file.find_read_only_other_window",
            "Visit a file read-only in another window and select it.",
            file("Find file read-only in other window: ", true),
            Handler::Async(|core, inv, args| find(core, inv, args, Visit::Other, true)),
        ),
    ] {
        reg.command(CommandDef::anywhere(name, doc, handler).with_args([spec]))?;
    }
    reg.command(
        CommandDef::anywhere(
            "file.save",
            "Save the current buffer to its file, asking for a name for a new document.",
            Handler::Async(save_buffer),
        )
        .with_flags(CmdFlags::NO_REPEAT),
    )?;
    reg.command(
        CommandDef::anywhere(
            "file.write",
            "Save the current buffer to another file and visit it. In an ACP conversation, write a copy and keep the conversation open.",
            Handler::Async(write),
        )
        .with_args([ArgSpec::File {
            prompt: Arc::from("Write file: "),
            must_exist: false,
            dir_only: false,
        }])
        .with_flags(CmdFlags::NO_REPEAT),
    )?;
    reg.command(CommandDef::anywhere(
        "file.find_root",
        "Visit the current project's root directory (else the buffer's directory).",
        Handler::Async(find_root_dir),
    ))?;
    let paths: [crate::SyncCommand; 3] = [
        (
            "path.copy_name",
            "Copy the visited file's name (the buffer's name without a file).\nAn active region adds its lines as `PATH:N` or `PATH:N-M`.",
            copy_name,
        ),
        (
            "path.copy_dir",
            "Copy the visited file's directory (\\[prefix.universal]: with links resolved).",
            copy_dir,
        ),
        (
            "path.copy_full",
            "Copy the visited file's full path, with the region's lines after it (`:12`, `:12-20`) while one is \
             active (\\[prefix.universal]: with links resolved).",
            copy_full,
        ),
    ];
    for (name, doc, handler) in paths {
        reg.command(CommandDef::anywhere(name, doc, Handler::Sync(handler)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copying_a_file_and_its_directory_uses_shown_windows_paths() {
        let dir = Path::new(r"C:\Users\you/home/source");
        let path = dir.join("main.rs");
        let copy = |part| copied_text(part, "main.rs", Some(&path), dir, Style::Windows).0;
        assert_eq!(copy(Copied::Full), "C:/Users/you/home/source/main.rs");
        assert_eq!(copy(Copied::Dir), "C:/Users/you/home/source");
        assert_eq!(copy(Copied::Name), "main.rs");
        assert_eq!(
            copied_text(Copied::Dir, "scratch", None, Path::new(r"C:\"), Style::Windows).0,
            "C:/"
        );
    }
}
