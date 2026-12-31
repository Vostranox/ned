// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Save through symlinks and recheck the revision just before publication or overwrite.
//! Another writer can still intervene between the check and the first change.
//! Kernel files may report misleading sizes, reject sync or return different text
//! after a successful write. Invalidate their metadata to force a reread.

use std::fs::File;
use std::io::{self, Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};

use super::atomic;
use super::local::written_stat;
use super::save_copies::SafetyCopy;
use super::vfs::{ChangedOnDisk, Expect, FileKind, How, Revision, SaveRequest, SavedFile, Stat};
use crate::dirs;

#[cfg(unix)]
mod attributes;
#[cfg(unix)]
pub(super) mod unix;
#[cfg(unix)]
use unix as os;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as os;

use os::{Place, Saver, Stage};

const ANY_TRIES: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Resolved,
    Copying,
    Copied,
    /// The new text is in the file, not yet synced or compared.
    Written,
    /// Before publishing a temporary file or overwriting a write-only file.
    Publishing,
    Published,
}

type Hook<'a> = &'a mut dyn FnMut(Step) -> io::Result<()>;

#[derive(Clone, Copy, Debug)]
struct Found {
    kind: FileKind,
    mode: u32,
    revision: Revision,
}

#[derive(Clone, Copy)]
struct Approved<'a> {
    found: Found,
    request: &'a SaveRequest,
}

impl Approved<'_> {
    fn check_contents(&self, place: &Place) -> io::Result<()> {
        if let Some(hash) = self.request.expected_hash {
            self.check(place.look()?)?;
            let file = place.open(Open::Read).map_err(not_of_the_file)?;
            if self.found.revision.id.is_some() && super::local::file_id(&file)? != self.found.revision.id {
                return Err(ChangedOnDisk.into());
            }
            let bytes = file.take(self.request.hash_prefix.map_or(u64::MAX, |len| len as u64));
            if super::ops::content_hash(bytes).map_err(not_of_the_file)? != hash {
                return Err(ChangedOnDisk.into());
            }
        }
        self.check(place.look()?)
    }

    /// Even `Expect::Any` relies on the original identity and link count to choose a save strategy.
    fn check(&self, now: Option<Found>) -> io::Result<()> {
        let first = &self.found.revision;
        let same = now.is_some_and(|now| {
            let expected = match self.request.expect {
                Expect::Absent => false,
                Expect::Present(revision) if now.kind == FileKind::File => revision.is_still(&now.revision),
                Expect::Present(revision) => {
                    revision.id.is_none() || now.revision.id.is_none() || revision.id == now.revision.id
                }
                Expect::Any => true,
            };
            expected
                && now.kind == self.found.kind
                && (now.revision.id, now.revision.links) == (first.id, first.links)
        });
        if same { Ok(()) } else { Err(ChangedOnDisk.into()) }
    }
}

struct Written {
    /// Unix closes the staged file before rename, so verification uses its saved ID.
    file: Option<File>,
    stat: Stat,
    how: How,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Astray {
    name: PathBuf,
    at: Option<PathBuf>,
    removed: bool,
}

impl Astray {
    pub fn new(name: &Path, at: Option<PathBuf>, removed: bool) -> Self {
        Self {
            name: name.to_owned(),
            at,
            removed,
        }
    }

    pub fn describe(&self, shown: impl Fn(&Path) -> String) -> String {
        let name = shown(&self.name);
        let what = if self.removed {
            format!("{name} was removed during the save")
        } else {
            format!("{name} no longer names the file written")
        };
        match &self.at {
            Some(at) => format!("{what}; the text is in {}", shown(at)),
            None => what,
        }
    }

    pub fn of(err: &io::Error) -> Option<&Self> {
        err.get_ref()?.downcast_ref()
    }
}

impl std::fmt::Display for Astray {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.describe(|path| crate::path::shown(path).into_owned()))
    }
}

impl std::error::Error for Astray {}

/// In-place errors name any retained backup. [`Astray`] means the name no longer
/// leads to the file written. Directory sync errors after publication are logged.
pub fn save_named(name: &Path, data: &[u8], request: &SaveRequest) -> io::Result<SavedFile> {
    save_hooked(name, data, request, &Saver::current(), &mut |_| Ok(()))
}

#[derive(Debug)]
pub struct FileSnapshot<'a> {
    name: &'a Path,
    original: Option<(Revision, Vec<u8>)>,
}

impl<'a> FileSnapshot<'a> {
    /// Reads the revision and bytes from the same open file.
    pub fn read(name: &'a Path) -> io::Result<Self> {
        dirs::check_access(name)?;
        let original = if let Some(mut file) = super::if_present(super::local::open_regular(name))? {
            let revision = Revision::from(&written_stat(&file, name)?);
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            Some((revision, bytes))
        } else {
            None
        };
        Ok(Self { name, original })
    }

    pub fn bytes(&self) -> Option<&[u8]> {
        self.original.as_ref().map(|(_, bytes)| bytes.as_slice())
    }

    /// On [`not_as_expected`](super::not_as_expected), read and edit again.
    pub fn save(&self, data: &[u8], copies: Option<PathBuf>) -> io::Result<SavedFile> {
        self.save_with(
            data,
            SaveRequest {
                copies,
                ..SaveRequest::default()
            },
        )
    }

    /// The snapshot overrides the requested revision and hash.
    pub fn save_with(&self, data: &[u8], request: SaveRequest) -> io::Result<SavedFile> {
        let request = SaveRequest {
            expect: self
                .original
                .as_ref()
                .map_or(Expect::Absent, |(rev, _)| Expect::Present(*rev)),
            expected_hash: self.bytes().map(xxhash_rust::xxh3::xxh3_128),
            hash_prefix: None,
            ..request
        };
        save_named(self.name, data, &request)
    }
}

fn save_hooked(
    name: &Path,
    data: &[u8],
    request: &SaveRequest,
    saver: &Saver,
    hook: Hook<'_>,
) -> io::Result<SavedFile> {
    let mut tries = 1;
    let (place, written) = loop {
        match write(name, data, request, saver, hook) {
            // Only an unconditional save may retry against a different file.
            Err(err)
                if request.expect == Expect::Any
                    && request.expected_hash.is_none()
                    && super::not_as_expected(&err)
                    && tries < ANY_TRIES =>
            {
                tries += 1;
            }
            result => break result?,
        }
    };
    if written.how != How::InPlace {
        atomic::after_save(name, place.sync());
    }
    hook(Step::Published)?;
    let referent = verify(name, &place, &written, saver)?;
    Ok(SavedFile {
        stat: written.stat,
        hash: xxhash_rust::xxh3::xxh3_128(data),
        how: written.how,
        referent,
    })
}

fn write(
    name: &Path,
    data: &[u8],
    request: &SaveRequest,
    saver: &Saver,
    hook: Hook<'_>,
) -> io::Result<(Place, Written)> {
    dirs::check_access(name)?;
    let create_parents = request.create_parents && !matches!(request.expect, Expect::Present(_));
    let place = Place::resolve(name, saver, create_parents, request.no_follow)?;
    if dirs::test_guard_armed()
        && let Some(path) = place.path()
    {
        dirs::check_access(&path)?;
    }
    hook(Step::Resolved)?;
    let Some(found) = place.found else {
        if request.expected_hash.is_some() || matches!(request.expect, Expect::Present(_)) {
            return Err(ChangedOnDisk.into());
        }
        let written = create(&place, data, request, hook)?;
        return Ok((place, written));
    };
    if request.expect == Expect::Absent {
        return Err(os::already_exists());
    }
    if request.expected_hash.is_some() && found.kind != FileKind::File {
        return Err(ChangedOnDisk.into());
    }
    let approved = Approved { found, request };
    approved.check(Some(found))?;
    let written = match found.kind {
        FileKind::Dir => Err(os::is_a_directory()),
        FileKind::File => save_existing(name, &place, approved, data, hook),
        // Opening a pipe or a device to write into it could block.
        FileKind::Other | FileKind::Symlink => match place.stage(Some(found.mode)) {
            Ok(stage) => replace(&place, stage, approved, data, hook),
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                Err(io::Error::new(err.kind(), "not a regular file"))
            }
            Err(err) => Err(err),
        },
    }?;
    Ok((place, written))
}

fn create(place: &Place, data: &[u8], request: &SaveRequest, hook: Hook<'_>) -> io::Result<Written> {
    let mode = request.new_file_mode;
    // A copy can narrow the creation mode without requiring a subsequent chmod.
    let create_mode = mode.or_else(|| request.new_file_most.map(|m| 0o666 & (m | 0o600)));
    let mut stage = place.stage(create_mode)?;
    let stat = stage.fill(data, mode)?;
    hook(Step::Publishing)?;
    let (file, stat) = match stage.publish_new(stat) {
        Ok(published) => published,
        Err((err, stage)) if os::cannot_publish(&err) => {
            drop(stage);
            return create_in_place(place, data, create_mode, mode);
        }
        Err((err, _)) => return Err(err),
    };
    Ok(Written {
        file,
        stat,
        how: How::Create,
    })
}

/// Without exclusive rename or hard links, a crash can leave a partial file.
fn create_in_place(
    place: &Place,
    data: &[u8],
    create_mode: Option<u32>,
    mode: Option<u32>,
) -> io::Result<Written> {
    let mut file = place.create(create_mode)?;
    let stat = os::fill(&mut file, data, mode).and_then(|()| written_stat(&file, &place.shown()));
    let stat = match stat {
        Ok(stat) => stat,
        Err(err) => {
            place.remove_if(&file);
            return Err(err);
        }
    };
    Ok(Written {
        file: Some(file),
        stat,
        how: How::Create,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reason {
    Names,
    Directory,
    #[cfg(unix)]
    Owner,
    #[cfg(unix)]
    Mode,
    #[cfg(unix)]
    Attributes,
    #[cfg(unix)]
    Flags,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Strategy {
    Replace,
    InPlace(Reason),
}

fn save_existing(
    name: &Path,
    place: &Place,
    approved: Approved<'_>,
    data: &[u8],
    hook: Hook<'_>,
) -> io::Result<Written> {
    let Approved { found, request } = approved;
    let same = |file: File| {
        let id = super::local::file_id(&file)?;
        if found.revision.id.is_some() && id != found.revision.id {
            return Err(ChangedOnDisk.into());
        }
        Ok(file)
    };
    // A write-only file cannot satisfy a content check.
    let old = match place.open(Open::Read).and_then(same) {
        Ok(file) => Some(file),
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied && request.expected_hash.is_none() => None,
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => return Err(not_of_the_file(err)),
        Err(err) => return Err(err),
    };
    let readable = old.is_some();
    let in_place = |reason: Reason, hook: Hook<'_>| {
        tracing::debug!(target: "ned_platform", file = %name.display(), ?reason, "saving in place");
        write_in_place(place, approved, readable, data, hook)
    };
    if found.revision.links > 1 && readable && !request.replace_protected {
        return in_place(Reason::Names, hook);
    }
    let stage = match place.stage(Some(found.mode)) {
        Ok(stage) => stage,
        // `/proc` answers that a new name does not exist.
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
            ) =>
        {
            return in_place(Reason::Directory, hook);
        }
        #[cfg(target_os = "linux")]
        Err(err) if err.kind() == io::ErrorKind::ReadOnlyFilesystem && readable && place.is_file_mount() => {
            return in_place(Reason::Directory, hook);
        }
        Err(err) => return Err(err),
    };
    if let Some(old) = old {
        let strategy = stage.take_attributes(&old)?;
        // SMB can refuse replacement of an open file. Older Linux clients could lose both files.
        drop(old);
        if let Strategy::InPlace(reason) = strategy
            && !request.replace_protected
        {
            drop(stage);
            return in_place(reason, hook);
        }
    }
    replace(place, stage, approved, data, hook)
}

fn replace(
    place: &Place,
    mut stage: Stage<'_>,
    approved: Approved<'_>,
    data: &[u8],
    hook: Hook<'_>,
) -> io::Result<Written> {
    let stat = stage.fill(data, Some(approved.found.mode))?;
    hook(Step::Publishing)?;
    approved.check_contents(place)?;
    #[cfg(unix)]
    let result = stage.replace(stat);
    #[cfg(windows)]
    let result = stage.replace(stat, approved);
    // Only a busy rename onto a file mount can switch to a checked write in place.
    #[cfg(target_os = "linux")]
    if let Err(err) = &result
        && err.kind() == io::ErrorKind::ResourceBusy
        && place.is_file_mount()
    {
        return write_in_place(place, approved, true, data, hook);
    }
    let (file, stat) = result?;
    Ok(Written {
        file,
        stat,
        how: How::Replace,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Open {
    Read,
    ReadWrite,
    Write,
}

fn write_in_place(
    place: &Place,
    approved: Approved<'_>,
    readable: bool,
    data: &[u8],
    hook: Hook<'_>,
) -> io::Result<Written> {
    let found = approved.found.revision;
    if found.links > 1 && approved.request.no_follow && approved.request.replace_protected {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    if !readable && found.links > 1 {
        return Err(io::Error::other(
            "it has several names and cannot be read for a safety copy",
        ));
    }
    let open = if readable { Open::ReadWrite } else { Open::Write };
    let mut file = place.open(open)?;
    let Some(id) = super::local::file_id(&file)?.filter(|id| found.id.is_none_or(|found| found == *id))
    else {
        return Err(ChangedOnDisk.into());
    };
    if !readable {
        approved.check_contents(place)?;
        overwrite(&mut file, data)?;
        atomic::sync_to_disk(&file)?;
        let mut stat = written_stat(&file, &place.shown())?;
        // Cannot verify the write. Force a hash check on the next save.
        stat.id = None;
        stat.mtime = None;
        return Ok(Written {
            file: Some(file),
            stat,
            how: How::InPlace,
        });
    }
    let copies = approved.request.copies.as_deref().ok_or_else(|| {
        io::Error::other("it can only be written in place, and there is no directory for a safety copy")
    })?;
    let copy = hook(Step::Copying)
        .and_then(|()| SafetyCopy::make(copies, &place.shown(), id, &mut file))
        .map_err(|err| {
            let (copies, reason) = (crate::path::shown(copies), reason(&err));
            let text = format!("cannot keep a safety copy in {copies}: {reason}");
            not_of_the_file(io::Error::new(err.kind(), text))
        })?;
    let mut kernel = false;
    let result = hook(Step::Copied)
        .and_then(|()| approved.check_contents(place))
        .and_then(|()| {
            let told = file.metadata()?.len();
            kernel = told == found.len && told != copy.held;
            if kernel {
                // Kernel settings accept or reject the whole write. There is no partial write to undo.
                copy.discard();
            }
            overwrite(&mut file, data)?;
            hook(Step::Written)?;
            match atomic::sync_to_disk(&file) {
                Err(err) if kernel || err.kind() == io::ErrorKind::InvalidInput => kernel = true,
                synced => synced?,
            }
            // The metadata comes before the comparison: a write in between shows as a change later.
            let mut stat = written_stat(&file, &place.shown())?;
            file.rewind()?;
            if stat.len == data.len() as u64 && super::ops::same_contents(&file, data)? {
                return Ok(stat);
            }
            file.rewind()?;
            if kernel || (file.read(&mut [0])? > 0 && file.metadata()?.len() == 0) {
                stat.id = None;
                stat.mtime = None;
                return Ok(stat);
            }
            Err(io::Error::other(
                "another program wrote to the file during the save",
            ))
        });
    match result {
        Ok(stat) => {
            copy.discard();
            Ok(Written {
                file: Some(file),
                stat,
                how: How::InPlace,
            })
        }
        Err(err) if super::not_as_expected(&err) => {
            copy.discard();
            Err(err)
        }
        Err(err) if kernel => Err(err),
        Err(err) => Err(kept_copy(&err, copy.path())),
    }
}

fn reason(err: &io::Error) -> String {
    let text = err.to_string();
    let bare = err.raw_os_error().and_then(|code| {
        text.strip_suffix(&format!(" (os error {code})"))
            .map(str::to_owned)
    });
    bare.unwrap_or(text)
}

fn kept_copy(err: &io::Error, copy: &Path) -> io::Error {
    let text = format!("{}; the old text is at {}", reason(err), crate::path::shown(copy));
    not_of_the_file(io::Error::new(err.kind(), text))
}

/// A backup error must not trigger a root prompt or a conflict at the original name.
fn not_of_the_file(err: io::Error) -> io::Error {
    // Revalidation needs the native code to recognize a temporary sharing lock.
    if super::ops::sharing_violation(&err) {
        return err;
    }
    match err.kind() {
        io::ErrorKind::PermissionDenied | io::ErrorKind::AlreadyExists => io::Error::other(err.to_string()),
        _ => err,
    }
}

fn overwrite(file: &mut File, data: &[u8]) -> io::Result<()> {
    let mode = file.metadata()?.permissions();
    file.rewind()?;
    file.write_all(data)?;
    file.set_len(data.len() as u64)?;
    // Unix takes the set-id bits off a file an ordinary user writes to. Only its owner can put them back.
    if file.metadata().is_ok_and(|now| now.permissions() != mode) {
        let _ = file.set_permissions(mode);
    }
    Ok(())
}

/// If the file was replaced or removed after publication, leave that change to the watcher.
/// Report [`Astray`] if the saved file survives under a different name.
fn verify(name: &Path, place: &Place, written: &Written, saver: &Saver) -> io::Result<Option<PathBuf>> {
    let id = match &written.file {
        Some(file) => super::local::file_id(file).ok().flatten(),
        None => written.stat.id,
    };
    let found = os::look_again(name, saver);
    if matches!(&found, Ok(now @ Some(_)) if *now == id) {
        return Ok(crate::path::canonical(name).ok());
    }
    let at = match &written.file {
        Some(file) if os::links(file).is_ok_and(|links| links > 0) => os::path_of(file),
        None if place.holds(id) => place.path(),
        _ => return Ok(None),
    };
    let removed = match &found {
        Ok(found) => found.is_none(),
        Err(err) => err.kind() == io::ErrorKind::NotFound,
    };
    Err(io::Error::other(Astray::new(name, at, removed)))
}

#[cfg(test)]
mod tests;
