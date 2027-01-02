// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! File marks share visibility options across the mode line, tabs and buffer switcher.
//! The window title also follows `modeline.modified_mark`.

use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use ned_base::{BufferId, ViewId};
use ned_display::icon::{SPINNER_STEPS, SPINNER_STEPS_PER_GLYPH};
use ned_display::{Icon, IconShape, MouseButton};
use ned_platform::fs::ssh::is_remote;
use smallvec::SmallVec;

use super::privileged::{self, SUDO_EDIT};
use super::sync;
use crate::buffer::kind::Role;
use crate::buffer::{Buffer, BufferFlags, BufferKind};
use crate::editor::Editor;
use crate::face::FaceSpec;
use crate::keymap::describe::KeyNames;
use crate::option::opt;
use crate::redisplay::modeline::{BUSY_MARK, CONFLICT_MARK, MODIFIED_MARK, READ_ONLY_MARK};
use crate::registry::{RegisterError, Registrar};

/// Leave the dot's colour unset so it inherits the buffer name's foreground.
pub const MODIFIED_FACE: &str = "file-mark-modified";
pub const READ_ONLY_FACE: &str = "file-mark-read-only";
pub const CONFLICT_FACE: &str = "file-mark-conflict";
pub const BUSY_FACE: &str = "file-mark-busy";

/// Time per text glyph. The graphical spinner advances several times per glyph.
pub const SPIN: Duration = Duration::from_millis(120);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileMark {
    Busy,
    Modified,
    Conflict,
    ReadOnly,
}

impl FileMark {
    pub fn icon(self) -> Icon {
        match self {
            FileMark::Busy => Icon::SPINNER,
            FileMark::Modified => Icon::DOT,
            FileMark::Conflict => Icon::WARNING,
            FileMark::ReadOnly => Icon::LOCK,
        }
    }

    pub fn face(self) -> &'static str {
        match self {
            FileMark::Busy => BUSY_FACE,
            FileMark::Modified => MODIFIED_FACE,
            FileMark::Conflict => CONFLICT_FACE,
            FileMark::ReadOnly => READ_ONLY_FACE,
        }
    }
}

/// Show the lock on Git revisions and index contents, but leave it inactive.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GitText;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReadOnlyWhy {
    NotWritable,
    RemoteNotWritable,
    Made,
    Git,
    Decrypted,
}

/// The spinner replaces the unsaved dot. During a load it is the only mark.
pub fn marks(ed: &Editor, b: &Buffer) -> SmallVec<[FileMark; 3]> {
    let mut marks = SmallVec::new();
    let file = b.file.is_some();
    let loading = b.flags.contains(BufferFlags::LOADING);
    let saving = sync::state(ed, b.id).is_some_and(|s| s.saving > 0);
    if file && (loading || saving) {
        marks.push(FileMark::Busy);
        if loading {
            return marks;
        }
    } else if b.unsaved_file() {
        marks.push(FileMark::Modified);
    }
    if b.flags.contains(BufferFlags::CONFLICT) {
        marks.push(FileMark::Conflict);
    }
    if b.flags.contains(BufferFlags::READ_ONLY) && locks(ed, b) {
        marks.push(FileMark::ReadOnly);
    }
    marks
}

/// Keep the lock for read-only views of file contents.
fn locks(ed: &Editor, b: &Buffer) -> bool {
    let text = matches!(b.kind, BufferKind::File | BufferKind::Scratch)
        && matches!(b.props.role, Role::File | Role::Scratch);
    (text || b.is_decrypted() || b.ext.get::<GitText>().is_some())
        && crate::image::display(ed, b.id).is_none()
}

pub fn icons(ed: &Editor, b: &Buffer, view: ViewId) -> SmallVec<[FileMark; 3]> {
    let mut marks = marks(ed, b);
    marks.retain(|mark| {
        let shown = match mark {
            FileMark::Busy => BUSY_MARK,
            FileMark::Modified => MODIFIED_MARK,
            FileMark::Conflict => CONFLICT_MARK,
            FileMark::ReadOnly => READ_ONLY_MARK,
        };
        opt(ed, shown, b.id, view)
    });
    marks
}

pub fn read_only_why(ed: &Editor, b: BufferId) -> Option<ReadOnlyWhy> {
    let buffer = ed.buffers.get(b)?;
    if !buffer.flags.contains(BufferFlags::READ_ONLY) {
        return None;
    }
    if buffer.is_decrypted() {
        return Some(ReadOnlyWhy::Decrypted);
    }
    if buffer.ext.get::<GitText>().is_some() {
        return Some(ReadOnlyWhy::Git);
    }
    Some(match buffer.file.as_ref().filter(|f| f.write_protected) {
        Some(file) if is_remote(&file.path) => ReadOnlyWhy::RemoteNotWritable,
        Some(_) if !privileged::is_privileged(ed, b) => ReadOnlyWhy::NotWritable,
        _ => ReadOnlyWhy::Made,
    })
}

pub fn refusal(ed: &Editor, b: BufferId) -> String {
    let Some(buffer) = ed.buffers.get(b) else {
        return String::from("The buffer is read-only");
    };
    let name = buffer.name();
    let why = read_only_why(ed, b);
    if why == Some(ReadOnlyWhy::Decrypted) {
        return "Decrypted buffers are read-only".to_owned();
    }
    if why == Some(ReadOnlyWhy::Git) {
        return format!("{name} is read-only: the file as git holds it");
    }
    if matches!(buffer.props.role, Role::Tool | Role::Internal) {
        return format!("{name} is read-only");
    }
    match why {
        Some(ReadOnlyWhy::RemoteNotWritable) => format!("{name} is read-only: you may not write its file"),
        Some(ReadOnlyWhy::NotWritable) => {
            format!(
                "{name} is read-only: you may not write its file; {} edits it as root",
                KeyNames::new(ed, b).key(SUDO_EDIT)
            )
        }
        _ => format!(
            "{name} is read-only: {} makes it editable",
            KeyNames::new(ed, b).key("buffer.read_only_toggle")
        ),
    }
}

/// Only mode line marks have their own actions. Clicking a tab's mark selects the tab.
pub fn describe(ed: &Editor, b: BufferId, mark: FileMark, view: Option<ViewId>) -> String {
    let why = read_only_why(ed, b);
    let state = match mark {
        FileMark::Busy => {
            let loading = ed
                .buffers
                .get(b)
                .is_some_and(|b| b.flags.contains(BufferFlags::LOADING));
            if loading { "Loading" } else { "Saving" }
        }
        FileMark::Modified => "Unsaved changes",
        FileMark::Conflict => "Changed on disk",
        FileMark::ReadOnly => match why {
            Some(ReadOnlyWhy::NotWritable | ReadOnlyWhy::RemoteNotWritable) => {
                "Read-only: you may not write the file"
            }
            Some(ReadOnlyWhy::Git) => "Read-only: the file as git holds it",
            Some(ReadOnlyWhy::Decrypted) => "Read-only: decrypted text",
            _ => "Read-only",
        },
    };
    let hint = match mark {
        FileMark::Busy => None,
        FileMark::Modified => Some("click to save"),
        FileMark::Conflict => Some("click to compare, mouse-3 to take the disk's text"),
        FileMark::ReadOnly => match why {
            Some(ReadOnlyWhy::Git | ReadOnlyWhy::RemoteNotWritable | ReadOnlyWhy::Decrypted) => None,
            Some(ReadOnlyWhy::NotWritable) => Some("click to edit it as root"),
            _ => Some("click or \\[buffer.read_only_toggle] to make it editable"),
        },
    };
    match view
        .zip(hint)
        .map(|(v, hint)| KeyNames::in_view(ed, v).substitute(hint).into_owned())
    {
        Some(hint) => format!("{state}; {hint}"),
        None => state.to_owned(),
    }
}

pub fn command(ed: &Editor, b: BufferId, mark: FileMark, button: MouseButton) -> Option<&'static str> {
    match (mark, button) {
        (FileMark::Modified, MouseButton::Left) => Some("file.save"),
        (FileMark::ReadOnly, MouseButton::Left) => match read_only_why(ed, b) {
            Some(ReadOnlyWhy::NotWritable) => Some(SUDO_EDIT),
            Some(ReadOnlyWhy::Git | ReadOnlyWhy::RemoteNotWritable | ReadOnlyWhy::Decrypted) => None,
            _ => Some("buffer.read_only_toggle"),
        },
        (FileMark::Conflict, MouseButton::Left) => Some("file.conflict_diff"),
        (FileMark::Conflict, MouseButton::Right) => Some("file.conflict_take_disk"),
        _ => None,
    }
}

pub fn unsaved(ed: &Editor) -> Vec<BufferId> {
    let mut found: Vec<&Buffer> = ed
        .buffers
        .iter()
        .map(|(_, b)| b)
        .filter(|b| b.unsaved_text() || b.unsaved_scratch())
        .collect();
    found.sort_by(|a, b| a.name().cmp(b.name()));
    found.into_iter().map(|b| b.id).collect()
}

pub(crate) fn protect(ed: &mut Editor, b: BufferId) {
    if let Some(buffer) = ed.buffers.get_mut(b) {
        buffer.flags.insert(BufferFlags::READ_ONLY);
        if let Some(file) = buffer.file.as_mut() {
            file.write_protected = true;
        }
    }
}

/// Restored write access only clears a lock caused by permissions. Raw views stay read-only.
pub(crate) fn recheck(ed: &mut Editor, b: BufferId, writable: bool, raw: bool) {
    if !writable {
        protect(ed, b);
        return;
    }
    let Some(buffer) = ed.buffers.get_mut(b) else {
        return;
    };
    let was_protected = buffer
        .file
        .as_mut()
        .is_some_and(|file| std::mem::take(&mut file.write_protected));
    if was_protected && !raw && !buffer.explicitly_read_only() {
        buffer.flags.remove(BufferFlags::READ_ONLY);
    }
}

/// Text readers share redisplay's phase without needing an editor update per step.
#[derive(Clone, Debug, Default)]
struct Phase(Rc<Cell<u8>>);

pub fn spinner_frame(ed: &Editor) -> usize {
    usize::from(spinner_step(ed) / SPINNER_STEPS_PER_GLYPH)
}

#[derive(Debug, Default)]
pub(crate) struct Spinner {
    phase: Phase,
    pub(crate) next: Option<Instant>,
}

impl Spinner {
    pub(crate) fn show(&mut self, ed: &mut Editor, now: Instant) -> u8 {
        if self.next.is_none() {
            self.phase = ed.ext.get_or_default::<Phase>().clone();
            self.next = Some(now + SPIN / u32::from(SPINNER_STEPS_PER_GLYPH));
        }
        self.advance(now)
    }

    pub(crate) fn stop(&mut self) {
        self.next = None;
        self.phase.0.set(0);
    }

    /// Skip missed steps and keep the original cadence.
    pub(crate) fn advance(&mut self, now: Instant) -> u8 {
        let Some(due) = self.next.filter(|&due| due <= now) else {
            return self.phase.0.get();
        };
        let interval = SPIN / u32::from(SPINNER_STEPS_PER_GLYPH);
        let late = (now - due).as_nanos();
        let steps = 1 + late / interval.as_nanos();
        let phase = (u128::from(self.phase.0.get()) + steps) % u128::from(SPINNER_STEPS);
        self.next = Some(now + interval - Duration::from_nanos((late % interval.as_nanos()) as u64));
        self.phase.0.set(phase as u8);
        phase as u8
    }
}

/// The arc position of a screenshot or hit test. It never starts or stops the clock.
pub(crate) fn spinner_step(ed: &Editor) -> u8 {
    ed.ext.get::<Phase>().map_or(0, |s| s.0.get())
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    let icon = |shape: IconShape| FaceSpec {
        icon: Some(shape),
        ..FaceSpec::default()
    };
    reg.face(MODIFIED_FACE, icon(IconShape::Dot));
    for (name, of, base) in [
        (READ_ONLY_FACE, IconShape::Lock, "shadow"),
        (CONFLICT_FACE, IconShape::Warning, "warning"),
        (BUSY_FACE, IconShape::Spinner, "shadow"),
    ] {
        let mut spec = icon(of);
        spec.inherit.push(crate::face::ensure_face(reg.editor(), base));
        reg.face(name, spec);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::visit;

    #[test]
    fn only_a_local_permission_lock_offers_to_edit_as_root() {
        visit::tests::with_file("permission-lock", async |t, b, _, _| {
            t.update(|cx| {
                let ed = cx.editor();
                let view = ed.focused_view(ed.focused_frame().unwrap()).unwrap();
                ed.show_buffer(view, b);
                let lock = FileMark::ReadOnly;
                protect(ed, b);
                assert_eq!(command(ed, b, lock, MouseButton::Left), Some(SUDO_EDIT));

                visit::bind_saved_file(cx, b, std::path::Path::new("/ssh:me@host:/etc/file.txt"));
                let ed = cx.editor();
                protect(ed, b);
                assert_eq!(
                    refusal(ed, b),
                    "file.txt is read-only: you may not write its file"
                );
                assert_eq!(
                    describe(ed, b, lock, Some(view)),
                    "Read-only: you may not write the file"
                );
                assert_eq!(command(ed, b, lock, MouseButton::Left), None);
            });
        });
    }
}
