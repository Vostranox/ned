// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! All directory watches share one nonblocking inotify descriptor.

use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Arc;

use tokio::io::Interest;
use tokio::io::unix::AsyncFd;

use super::engine::{AddError, EntryChange, EventSource, RawEvent, Watcher};

pub(super) type Wd = i32;

/// `IN_EXCL_UNLINK` skips events for open files after their names disappear.
const MASK: u32 = libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MODIFY
    | libc::IN_CLOSE_WRITE
    | libc::IN_ATTRIB
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF
    | libc::IN_EXCL_UNLINK
    | libc::IN_ONLYDIR;

/// The size of `struct inotify_event` before its name.
const HEADER: usize = 16;

const READ_BUFFER: usize = 64 << 10;

/// Bound each turn so a flood cannot starve commands and deadlines.
const MAX_READS: usize = 64;

/// The kernel's default `fs.inotify.max_queued_events`, when it cannot be read.
const MAX_QUEUED_EVENTS: usize = 16_384;

#[derive(Debug)]
pub(super) struct Inotify {
    file: File,
    max_queued: usize,
}

impl Inotify {
    /// `EMFILE` can mean the user reached `fs.inotify.max_user_instances`.
    pub(super) fn new() -> io::Result<Self> {
        let max_queued = std::fs::read_to_string("/proc/sys/fs/inotify/max_queued_events")
            .ok()
            .and_then(|n| n.trim().parse().ok())
            .unwrap_or(MAX_QUEUED_EVENTS);
        Ok(Self {
            file: File::from(init()?),
            max_queued,
        })
    }

    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        (&self.file).read(buf)
    }
}

impl AsRawFd for Inotify {
    fn as_raw_fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }
}

impl Watcher for Arc<Inotify> {
    type Key = Wd;

    fn add(&self, dir: &Path, follow: bool) -> Result<Wd, AddError> {
        let path = CString::new(dir.as_os_str().as_bytes())
            .map_err(|_| AddError::Other(io::Error::from(io::ErrorKind::InvalidInput)))?;
        let mask = if follow { MASK } else { MASK | libc::IN_DONT_FOLLOW };
        add_watch(&self.file, &path, mask).map_err(|err| match err.raw_os_error() {
            // ENOSPC here can mean the user has run out of watches.
            Some(libc::ENOSPC) => AddError::NoRoom,
            Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP) => AddError::Missing,
            _ => AddError::Other(err),
        })
    }

    fn remove(&self, key: Wd) {
        // EINVAL: the kernel already dropped the watch with its directory; nothing is left to remove.
        let _ = remove_watch(&self.file, key);
    }

    /// Each removal queues `IN_IGNORED`. Leave half the queue for other events.
    fn removals_between_reads(&self) -> usize {
        (self.max_queued / 2).max(1)
    }

    /// The reactor may still signal readability until the next read returns `WouldBlock`.
    fn drain(&self, out: &mut Vec<RawEvent<Wd>>) {
        let mut buf = vec![0; READ_BUFFER];
        while let Ok(n @ 1..) = self.read(&mut buf) {
            decode(&buf[..n], out);
        }
    }
}

#[allow(unsafe_code, reason = "inotify_init1 has no wrapper in std")]
fn init() -> io::Result<OwnedFd> {
    // SAFETY: inotify_init1 takes flags only; it returns a new descriptor or -1.
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a descriptor this process just opened and nothing else owns or closes.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[allow(unsafe_code, reason = "inotify_add_watch has no wrapper in std")]
fn add_watch(file: &File, path: &CString, mask: u32) -> io::Result<Wd> {
    // SAFETY: the descriptor is open for the life of `file`, `path` is a NUL-terminated string that
    // outlives the call, and the kernel only reads it.
    let wd = unsafe { libc::inotify_add_watch(file.as_raw_fd(), path.as_ptr(), mask) };
    if wd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(wd)
}

#[allow(unsafe_code, reason = "inotify_rm_watch has no wrapper in std")]
fn remove_watch(file: &File, wd: Wd) -> io::Result<()> {
    // SAFETY: the descriptor is open for the life of `file`; the call takes plain integers.
    if unsafe { libc::inotify_rm_watch(file.as_raw_fd(), wd) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) struct Events {
    fd: AsyncFd<Arc<Inotify>>,
    buf: Vec<u8>,
}

impl Events {
    #[allow(unsafe_code, reason = "tokio's registration of a raw descriptor")]
    pub(super) fn new(inotify: Arc<Inotify>) -> io::Result<Self> {
        // SAFETY: the instance owns its descriptor, which stays open while any `Arc` holds it, so for the
        // life of the `AsyncFd` too, and `as_raw_fd` always returns that same descriptor.
        let fd = unsafe { AsyncFd::register_with_interest(inotify, Interest::READABLE) }?;
        Ok(Self {
            fd,
            buf: vec![0; READ_BUFFER],
        })
    }
}

impl EventSource for Events {
    type Key = Wd;

    /// Don't yield after the first record. A concurrent drain could dispatch newer events first.
    async fn next(&mut self, out: &mut Vec<RawEvent<Wd>>) -> io::Result<()> {
        'wait: loop {
            let mut ready = self.fd.readable().await?;
            for read in 0..MAX_READS {
                match ready.try_io(|fd| fd.get_ref().read(&mut self.buf)) {
                    Ok(Ok(n)) => decode(&self.buf[..n], out),
                    Ok(Err(err)) => return Err(err),
                    Err(_) if read == 0 => continue 'wait,
                    Err(_) => return Ok(()),
                }
            }
            return Ok(());
        }
    }
}

/// The kernel never splits a record across reads.
pub(super) fn decode(bytes: &[u8], out: &mut Vec<RawEvent<Wd>>) {
    let mut at = 0;
    while let Some(header) = bytes.get(at..at + HEADER) {
        let field = |i: usize| u32::from_ne_bytes([header[i], header[i + 1], header[i + 2], header[i + 3]]);
        let wd = field(0).cast_signed();
        let (mask, cookie) = (field(4), field(8));
        let len = usize::try_from(field(12)).unwrap_or(usize::MAX);
        let Some(name) = bytes.get(at + HEADER..at.saturating_add(HEADER).saturating_add(len)) else {
            return;
        };
        at += HEADER + len;
        // The name is padded with NULs to the record's length.
        let name = name.split(|b| *b == 0).next().unwrap_or_default();
        if let Some(event) = translate(wd, mask, cookie, name) {
            out.push(event);
        }
    }
}

/// An empty name refers to the watched directory itself.
fn translate(wd: Wd, mask: u32, cookie: u32, name: &[u8]) -> Option<RawEvent<Wd>> {
    if mask & libc::IN_Q_OVERFLOW != 0 {
        return Some(RawEvent::Overflow);
    }
    if mask & libc::IN_IGNORED != 0 {
        return Some(RawEvent::Dropped { key: wd });
    }
    if name.is_empty() {
        return if mask & (libc::IN_DELETE_SELF | libc::IN_UNMOUNT) != 0 {
            Some(RawEvent::Gone { key: wd })
        } else if mask & libc::IN_MOVE_SELF != 0 {
            Some(RawEvent::MovedSelf { key: wd })
        } else if mask & libc::IN_ATTRIB != 0 {
            Some(RawEvent::OwnMetadata { key: wd })
        } else {
            None
        };
    }
    let change = [
        (libc::IN_CREATE, EntryChange::Created),
        (libc::IN_DELETE, EntryChange::Removed),
        (libc::IN_MOVED_FROM, EntryChange::MovedFrom),
        (libc::IN_MOVED_TO, EntryChange::MovedTo),
        (libc::IN_MODIFY | libc::IN_CLOSE_WRITE, EntryChange::Modified),
        (libc::IN_ATTRIB, EntryChange::Metadata),
    ]
    .into_iter()
    .find(|(bits, _)| mask & bits != 0)?
    .1;
    Some(RawEvent::Entry {
        key: wd,
        name: OsString::from(OsStr::from_bytes(name)),
        change,
        is_dir: mask & libc::IN_ISDIR != 0,
        cookie,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(wd: i32, mask: u32, cookie: u32, name: &str) -> Vec<u8> {
        let mut padded = name.as_bytes().to_vec();
        if !padded.is_empty() {
            padded.resize(name.len().next_multiple_of(16) + 16, 0);
        }
        let mut bytes = Vec::new();
        bytes.extend(wd.to_ne_bytes());
        bytes.extend(mask.to_ne_bytes());
        bytes.extend(cookie.to_ne_bytes());
        bytes.extend(u32::try_from(padded.len()).unwrap().to_ne_bytes());
        bytes.extend(padded);
        bytes
    }

    #[test]
    fn events_decode_into_entries_moves_and_overflows() {
        let mut bytes = record(1, libc::IN_CREATE | libc::IN_ISDIR, 0, "src");
        bytes.extend(record(1, libc::IN_MOVED_FROM, 7, "a.tmp"));
        bytes.extend(record(2, libc::IN_MOVED_TO, 7, "a.txt"));
        bytes.extend(record(2, libc::IN_CLOSE_WRITE, 0, "b"));
        bytes.extend(record(3, libc::IN_DELETE_SELF, 0, ""));
        bytes.extend(record(3, libc::IN_IGNORED, 0, ""));
        bytes.extend(record(4, libc::IN_MOVE_SELF, 0, ""));
        bytes.extend(record(-1, libc::IN_Q_OVERFLOW, 0, ""));
        bytes.extend(record(1, libc::IN_OPEN, 0, "unwatched"));
        bytes.extend(&record(1, libc::IN_CREATE, 0, "cut")[..20]);
        let mut events = Vec::new();
        decode(&bytes, &mut events);
        let entry = |key, name: &str, change, is_dir, cookie| RawEvent::Entry {
            key,
            name: OsString::from(name),
            change,
            is_dir,
            cookie,
        };
        assert_eq!(
            events,
            [
                entry(1, "src", EntryChange::Created, true, 0),
                entry(1, "a.tmp", EntryChange::MovedFrom, false, 7),
                entry(2, "a.txt", EntryChange::MovedTo, false, 7),
                entry(2, "b", EntryChange::Modified, false, 0),
                RawEvent::Gone { key: 3 },
                RawEvent::Dropped { key: 3 },
                RawEvent::MovedSelf { key: 4 },
                RawEvent::Overflow,
            ]
        );
    }

    #[test]
    fn a_drain_reads_what_removed_watches_queued() {
        let dir = std::env::temp_dir().join(format!("ned-inotify-drain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let inotify = Arc::new(Inotify::new().unwrap());
        let wds: Vec<Wd> = (0..3)
            .map(|i| {
                let sub = dir.join(i.to_string());
                std::fs::create_dir_all(&sub).unwrap();
                inotify.add(&sub, false).unwrap()
            })
            .collect();
        for wd in &wds {
            inotify.remove(*wd);
        }
        let mut events = Vec::new();
        inotify.drain(&mut events);
        let dropped: Vec<RawEvent<Wd>> = wds.iter().map(|&key| RawEvent::Dropped { key }).collect();
        assert_eq!(events, dropped);
        inotify.drain(&mut events);
        assert_eq!(events.len(), 3, "nothing is left to read");
        assert!(inotify.removals_between_reads() >= 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
