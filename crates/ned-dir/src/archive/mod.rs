// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Browse archives as directories without unpacking them. Members open read-only.

pub mod index;
pub mod listing;
pub mod member;

use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use ned_base::{BufferId, ErrorKind, KeymapId, ModeId, ViewId};
use ned_core::command::{Args, CmdResult, CommandDef, Handler, Invocation, StaticPlace};
use ned_core::list::{self, Visit};
use ned_core::mode::{Detect, ModeDef, ModeKind};
use ned_core::registry::{RegisterError, Registrar};
use ned_core::{AsyncCx, CmdError, Cx};
use smallvec::SmallVec;

pub use self::index::Format;
pub use self::listing::{ARCHIVE_MODE, KIND};
use self::member::ReadError;

/// `None` tells the caller to visit the file normally, including when `bsdtar` is missing.
pub async fn visit(core: &AsyncCx, path: &Path, how: Visit) -> Option<Result<(), CmdError>> {
    let format = Format::of(path)?;
    match listing::visit(core, path, format, how).await {
        Ok(()) => Some(Ok(())),
        Err(ReadError::Missing) => None,
        Err(ReadError::Unreadable(why)) => {
            let said = format!("{why}: it is visited as a file");
            let _ = core.update(|cx| cx.editor().message(said));
            None
        }
        Err(ReadError::Failed(err)) => Some(Err(err)),
    }
}

/// [`ErrorKind::Unsupported`] tells the file visitor to fall back to an ordinary file.
pub async fn visit_listed(core: &AsyncCx, path: &Path, view: Option<ViewId>) -> Result<BufferId, CmdError> {
    let not_listed = || CmdError::failed(ErrorKind::Unsupported, &"not an archive these readers list");
    let format = Format::of(path).ok_or_else(not_listed)?;
    match listing::visit_in(core, path, format, view).await {
        Ok((buf, _)) => Ok(buf),
        Err(ReadError::Missing) => Err(not_listed()),
        Err(ReadError::Unreadable(why)) => {
            let said = format!("{why}: it is visited as a file");
            let _ = core.update(|cx| cx.editor().message(said));
            Err(not_listed())
        }
        Err(ReadError::Failed(err)) => Err(err),
    }
}

type SyncHandler = fn(&mut Cx<'_>, &Invocation, &Args) -> CmdResult;

const PLACE: &str = "In an archive listing (visiting an archive from a directory listing)";

const SYNC_COMMANDS: [(&str, &str, SyncHandler); 3] = [
    (
        "archive.mark",
        "mark the member at point and move to the next line",
        listing::mark,
    ),
    (
        "archive.unmark",
        "unmark the member at point and move to the next line",
        listing::unmark,
    ),
    ("archive.unmark_all", "unmark every member", listing::unmark_all),
];

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    reg.extension(ned_complete::act::ArchiveExtractor(listing::extract_here));
    if !listing::install_faces(reg.editor()) {
        return Err(RegisterError::Invalid(Arc::from(
            "the directory faces are not registered",
        )));
    }
    let list_mode = ned_core::mode::named(reg.editor(), "list")
        .ok_or_else(|| RegisterError::Invalid(Arc::from("the list mode is not defined")))?;
    let owner = reg.unit();
    let options = crate::buffer::truncated(reg);
    let mode: ModeId = reg.mode(ModeDef {
        id: ModeId(0),
        name: Arc::from(ARCHIVE_MODE),
        kind: ModeKind::Major,
        parent: Some(list_mode),
        extra_parents: SmallVec::new(),
        lighter: Some(Arc::from("Archive")),
        keymap: KeymapId(0),
        options,
        detect: Detect::default(),
        language: None,
        initial_state: None,
        setup: None,
        teardown: None,
        globalize: None,
        owner,
        doc: Arc::from(
            "An archive's members listed as a directory listing lists its files: members open \
             read-only, `C` extracts them.",
        ),
    })?;
    ned_core::decor::namespace(reg.editor(), listing::COLLAPSE);
    list::define_behavior(reg, mode, Rc::new(listing::ArchiveBehavior));
    reg.post_invocation(Rc::new(listing::LeaveHeader));
    for (name, what, run) in SYNC_COMMANDS {
        reg.command(CommandDef::at(
            StaticPlace::Modes(&["archive"]),
            name,
            &format!("{PLACE}: {what}."),
            Handler::Sync(run),
        ))?;
    }
    reg.command(CommandDef::at(
        StaticPlace::Modes(&["archive"]),
        "archive.sort",
        &format!("{PLACE}: toggle sorting by name and by date, newest first."),
        Handler::Async(listing::sort),
    ))?;
    reg.command(CommandDef::at(
        StaticPlace::Modes(&["archive"]),
        "archive.extract",
        &format!(
            "{PLACE}: write the marked members, or the one at point, into the prompted directory, directories \
             with their contents."
        ),
        Handler::Async(listing::extract),
    ))?;
    Ok(())
}
