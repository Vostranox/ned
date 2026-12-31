// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Image buffers keep the file's bytes as read-only text folded behind the picture.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use futures_util::future::LocalBoxFuture;
use ned_base::{BufferId, KeymapId, LanguageId, ModeId, UnitId};
use ned_core::buffer::BufferFlags;
use ned_core::command::{Args, CmdError, CmdResult, CommandDef, Handler, Invocation, StaticPlace};
use ned_core::cx::{AsyncCx, Cx};
use ned_core::editor::Editor;
use ned_core::event::hooks::HookErrors;
use ned_core::files::sync::{self, FileSync};
use ned_core::files::visit::{close_unused, find};
use ned_core::image::{self, Display, Format, Zoom};
use ned_core::mode::activate::{set_major, set_minor};
use ned_core::mode::def::{Detect, ModeDef, ModeKind};
use ned_core::mode::detect::detect;
use ned_core::mode::named;
use ned_core::registry::{RegisterError, Registrar};
use ned_core::value::{Callback, Value};
use smallvec::SmallVec;

pub const MODE: &str = "image";

/// Keeps the toggle binding available after switching to the text's major mode.
pub const TEXT_MODE: &str = "image-as-text";

const ZOOM_STEP: f32 = 1.2;

/// `ned_core::image::decode` caps the decoded size independently of the zoom.
const ZOOM_RANGE: (f32, f32) = (0.01, 64.0);

const FILES: [&str; 8] = [
    "*.png", "*.jpg", "*.jpeg", "*.jpe", "*.jfif", "*.gif", "*.webp", "*.svg",
];

const COMMANDS: [(&str, StaticPlace, &str, Handler); 10] = [
    (
        "image.zoom_adjust",
        StaticPlace::Modes(&["image"]),
        "In an image buffer (a visited picture file), in place of `ui.text_scale_adjust` (its keys and their \
         repeat): show the picture larger (+, =), smaller (-) or fitted to the window again (0).",
        Handler::Sync(zoom_adjust),
    ),
    (
        "image.zoom_in",
        StaticPlace::Modes(&["image"]),
        "In an image buffer (a visited picture file): show the picture 1.2 times larger.",
        Handler::Sync(zoom_in),
    ),
    (
        "image.zoom_out",
        StaticPlace::Modes(&["image"]),
        "In an image buffer (a visited picture file): show the picture 1.2 times smaller.",
        Handler::Sync(zoom_out),
    ),
    (
        "image.zoom_actual",
        StaticPlace::Modes(&["image"]),
        "In an image buffer (a visited picture file): show the picture at its natural size, one image pixel \
         per screen pixel.",
        Handler::Sync(zoom_actual),
    ),
    (
        "image.reset",
        StaticPlace::Modes(&["image"]),
        "In an image buffer (a visited picture file): fit the picture to the window again, upright.",
        Handler::Sync(reset),
    ),
    (
        "image.zoom_fit",
        StaticPlace::Modes(&["image"]),
        "In an image buffer (a visited picture file): fit the picture to the window again, never enlarging \
         it.",
        Handler::Sync(zoom_fit),
    ),
    (
        "image.rotate",
        StaticPlace::Modes(&["image"]),
        "In an image buffer (a visited picture file): turn the picture a quarter clockwise.",
        Handler::Sync(rotate),
    ),
    (
        "image.next_file",
        StaticPlace::Modes(&["image"]),
        "In an image buffer (a visited picture file): visit the next picture of the directory, by name, in \
         place of this one.",
        Handler::Async(next_file),
    ),
    (
        "image.previous_file",
        StaticPlace::Modes(&["image"]),
        "In an image buffer (a visited picture file): visit the previous picture of the directory, by name, \
         in place of this one.",
        Handler::Async(previous_file),
    ),
    (
        "image.toggle_text",
        StaticPlace::Modes(&["image-as-text", "image"]),
        "In an image buffer (a visited picture file): show the bytes of the picture as text, or the picture \
         again.",
        Handler::Sync(toggle_text),
    ),
];

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let page = named(reg.editor(), "page");
    reg.mode(major(page))?;
    reg.mode(text_mode())?;
    for (name, place, doc, handler) in COMMANDS {
        reg.command(CommandDef::at(place, name, doc, handler))?;
    }
    Ok(())
}

fn major(parent: Option<ModeId>) -> ModeDef {
    ModeDef {
        id: ModeId(0),
        name: Arc::from(MODE),
        kind: ModeKind::Major,
        parent,
        extra_parents: SmallVec::new(),
        lighter: Some(Arc::from("Image")),
        keymap: KeymapId(0),
        options: Vec::new(),
        detect: Detect {
            files: FILES.iter().map(|glob| Arc::from(*glob)).collect(),
            ..Detect::default()
        },
        language: None::<LanguageId>,
        initial_state: None,
        setup: Some(Callback::Rust(Rc::new(|cx, args| {
            if let Some(buffer) = args.first().and_then(Value::as_buffer) {
                show_picture(cx.editor(), buffer);
            }
            Ok(Value::Nil)
        }))),
        teardown: Some(Callback::Rust(Rc::new(|cx, args| {
            if let Some(buffer) = args.first().and_then(Value::as_buffer) {
                show_text(cx.editor(), buffer);
            }
            Ok(Value::Nil)
        }))),
        globalize: None,
        owner: UnitId::default(),
        doc: Arc::from(
            "A picture file shown as its picture: PNG, JPEG, GIF (animated), WebP and SVG, fitted to the \
             window. `\\<image>\\[image.zoom_in]` and `\\[image.zoom_out]` zoom, `\\[image.zoom_actual]` shows it 1:1, `\\[image.zoom_fit]` fits it again, `\\[image.reset]` fits it \
             upright, `\\[image.rotate]` turns it, `\\[image.next_file]` and `\\[image.previous_file]` visit the next and previous picture of the directory, \
             `\\[image.toggle_text]` shows its bytes as text.",
        ),
    }
}

fn text_mode() -> ModeDef {
    ModeDef {
        id: ModeId(0),
        name: Arc::from(TEXT_MODE),
        kind: ModeKind::Minor { global: false },
        parent: None,
        extra_parents: SmallVec::new(),
        lighter: None,
        keymap: KeymapId(0),
        options: Vec::new(),
        detect: Detect::default(),
        language: None::<LanguageId>,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner: UnitId::default(),
        doc: Arc::from(
            "The bytes of a picture shown as text: `\\<image-as-text>\\[image.toggle_text]` shows the picture again.",
        ),
    }
}

fn file_of(ed: &Editor, buffer: BufferId) -> Option<&Path> {
    Some(ed.buffers.get(buffer)?.file.as_ref()?.path.as_path())
}

fn show_picture(ed: &mut Editor, buffer: BufferId) {
    let Some(display) = file_of(ed, buffer).map(Display::fit) else {
        return;
    };
    if let Some(b) = ed.buffers.get_mut(buffer) {
        b.flags.insert(BufferFlags::READ_ONLY);
    }
    image::show(ed, buffer, display);
}

/// Remove only the restriction inherited from `page`.
fn show_text(ed: &mut Editor, buffer: BufferId) {
    image::hide(ed, buffer);
    let raw = sync::state(ed, buffer).is_some_and(FileSync::is_raw);
    if !raw
        && let Some(b) = ed.buffers.get_mut(buffer)
        && !b.explicitly_read_only()
    {
        b.flags.remove(BufferFlags::READ_ONLY);
    }
}

fn picture(ed: &Editor, buffer: BufferId) -> Option<&Display> {
    let mode = named(ed, MODE)?;
    ed.buffers.get(buffer).filter(|b| b.major == mode)?;
    image::display(ed, buffer)
}

fn shown(ed: &Editor, inv: &Invocation) -> Result<Display, CmdError> {
    picture(ed, inv.buffer)
        .cloned()
        .ok_or_else(|| CmdError::user("This buffer shows no picture"))
}

fn rezoom(cx: &mut Cx<'_>, inv: &Invocation, zoom: Zoom) -> CmdResult {
    let ed = cx.editor();
    let mut display = shown(ed, inv)?;
    display.zoom = zoom;
    // Wheel offsets belong to the old scale.
    display.offset = None;
    image::show(ed, inv.buffer, display);
    Ok(())
}

fn scale(cx: &mut Cx<'_>, inv: &Invocation) -> Result<f32, CmdError> {
    Ok(match shown(cx.editor(), inv)?.zoom {
        Zoom::Scale(factor) => factor,
        Zoom::Fit => image::fitted_scale(cx, inv.buffer).unwrap_or(1.0),
    })
}

fn zoom_in(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let scale = (scale(cx, inv)? * ZOOM_STEP).clamp(ZOOM_RANGE.0, ZOOM_RANGE.1);
    rezoom(cx, inv, Zoom::Scale(scale))
}

fn zoom_out(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let scale = smaller(scale(cx, inv)?);
    rezoom(cx, inv, Zoom::Scale(scale))
}

/// One step smaller than `scale`. The fit can be below the smallest zoom; it stays there.
fn smaller(scale: f32) -> f32 {
    (scale / ZOOM_STEP).max(ZOOM_RANGE.0.min(scale))
}

fn zoom_adjust(cx: &mut Cx<'_>, inv: &Invocation, args: &Args) -> CmdResult {
    ned_core::keymap::repeat::group_when_named(cx.editor(), inv);
    match ned_core::face::scale::wanted(&inv.keys) {
        Some(steps) if steps < 0 => zoom_out(cx, inv, args),
        Some(_) => zoom_in(cx, inv, args),
        None => zoom_fit(cx, inv, args),
    }
}

fn zoom_actual(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    rezoom(cx, inv, Zoom::Scale(1.0))
}

fn zoom_fit(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    rezoom(cx, inv, Zoom::Fit)
}

fn reset(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let mut display = shown(ed, inv)?;
    display.zoom = Zoom::Fit;
    display.turns = 0;
    image::show(ed, inv.buffer, display);
    Ok(())
}

fn rotate(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    let mut display = shown(ed, inv)?;
    display.turns = (display.turns + 1) % 4;
    image::show(ed, inv.buffer, display);
    Ok(())
}

fn toggle_text(cx: &mut Cx<'_>, inv: &Invocation, _args: &Args) -> CmdResult {
    let ed = cx.editor();
    ed.flush(inv.buffer);
    let (Some(major), Some(text)) = (named(ed, MODE), named(ed, TEXT_MODE)) else {
        return Err(CmdError::user("image-mode is not defined"));
    };
    let mode_error = |err: ned_core::mode::ModeError| CmdError::user(err.to_string());
    if picture(ed, inv.buffer).is_some() {
        let as_text = text_major(ed, inv.buffer, major);
        set_major(cx, inv.buffer, as_text).map_err(mode_error)?;
        set_minor(cx, inv.buffer, text, true, HookErrors::Report).map_err(mode_error)?;
    } else if let Some(b) = ed.buffers.get(inv.buffer)
        && b.minors.contains(&text)
    {
        set_minor(cx, inv.buffer, text, false, HookErrors::Report).map_err(mode_error)?;
        set_major(cx, inv.buffer, major).map_err(mode_error)?;
    }
    Ok(())
}

/// Detect from contents because the file name would select image-mode again.
fn text_major(ed: &mut Editor, buffer: BufferId, image: ModeId) -> ModeId {
    let text = ed.buffers.get(buffer).map(|b| b.text().clone());
    text.and_then(|text| detect(ed, None, &text))
        .filter(|mode| *mode != image)
        .unwrap_or(ned_core::buffer::lifecycle::PLAIN)
}

fn next_file(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { step_file(&core, &inv, Step::Next).await })
}

fn previous_file(core: AsyncCx, inv: Invocation, _args: Args) -> LocalBoxFuture<'static, CmdResult> {
    Box::pin(async move { step_file(&core, &inv, Step::Previous).await })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Next,
    Previous,
}

async fn step_file(core: &AsyncCx, inv: &Invocation, step: Step) -> CmdResult {
    let source = |ed: &Editor| picture(ed, inv.buffer).map(|p| Arc::clone(&p.source));
    let Some(path) = core.read(|r| source(r.editor()))? else {
        return Ok(());
    };
    // The visit only takes charge of the window once the directory search is over.
    let check_source = || -> CmdResult {
        let current = core.read(|r| {
            let ed = r.editor();
            crate::stale::check_view(ed, inv).is_ok() && source(ed).as_ref() == Some(&path)
        })?;
        current.then_some(()).ok_or(CmdError::Cancelled)
    };
    let dir = path
        .parent()
        .ok_or_else(|| CmdError::user("The file has no directory"))?
        .to_path_buf();
    let vfs = Arc::clone(&core.services().vfs);
    let activity = ned_core::redisplay::modeline::RunningActivity::begin(
        core,
        "pictures",
        format!("Reading {}", dir.display()),
    )?;
    let entries = activity.wait(inv, vfs.list_dir(&dir)).await?;
    check_source()?;
    let entries = entries.map_err(|err| CmdError::user(format!("Cannot list {}: {err}", dir.display())))?;
    let mut pictures = Vec::new();
    for entry in entries {
        use ned_platform::fs::FileKind;
        let path = dir.join(entry.name);
        if Format::of_path(&path).is_none() {
            continue;
        }
        let file = match entry.stat.kind {
            FileKind::File => true,
            FileKind::Symlink => {
                let stat = activity.wait(inv, vfs.stat(&path)).await?;
                check_source()?;
                stat.is_ok_and(|s| s.kind == FileKind::File)
            }
            _ => false,
        };
        if file {
            pictures.push(path);
        }
    }
    inv.cancel.check()?;
    pictures.sort();
    let target = neighbour(&pictures, &path, step).ok_or_else(|| {
        CmdError::user(match step {
            Step::Next => "No next image file",
            Step::Previous => "No previous image file",
        })
    })?;
    drop(activity);
    inv.cancel.check()?;
    check_source()?;
    find(core, inv.view, target, &inv.cancel).await?;
    core.update(|cx| close_unused(cx.editor(), inv.buffer))?;
    Ok(())
}

/// If the current file disappeared, its insertion point is already the next picture.
fn neighbour<'a>(sorted: &'a [PathBuf], current: &Path, step: Step) -> Option<&'a Path> {
    let at = sorted.partition_point(|p| p.as_path() < current);
    let found = sorted.get(at).is_some_and(|p| p == current);
    let index = match (step, found) {
        (Step::Next, true) => at + 1,
        (Step::Next, false) => at,
        (Step::Previous, _) => at.checked_sub(1)?,
    };
    sorted.get(index).map(PathBuf::as_path)
}
