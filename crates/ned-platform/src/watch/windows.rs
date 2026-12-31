// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Share one recursive `ReadDirectoryChangesExW` read per volume or UNC share.
//! Even with delete sharing a directory handle pins its ancestors. Extended records
//! identify removed directories so the hub can release their subtrees.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::Instant;

use super::MAX_CHANGES;
use super::engine::{EntryChange, MOVE_WAIT, RawEvent};
#[cfg(windows)]
pub(super) use backend::Rdcw;

mod action {
    pub(super) const ADDED: u32 = 1;
    pub(super) const REMOVED: u32 = 2;
    pub(super) const MODIFIED: u32 = 3;
    pub(super) const RENAMED_OLD_NAME: u32 = 4;
    pub(super) const RENAMED_NEW_NAME: u32 = 5;
}

const ATTRIBUTE_DIRECTORY: u32 = 0x10;

/// The hub skips junctions and symbolic links.
const ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

/// Where a `FILE_NOTIFY_EXTENDED_INFORMATION` record keeps its fields.
mod field {
    pub(super) const NEXT_ENTRY_OFFSET: usize = 0;
    pub(super) const ACTION: usize = 4;
    pub(super) const FILE_ATTRIBUTES: usize = 56;
    pub(super) const FILE_ID: usize = 64;
    pub(super) const FILE_NAME_LENGTH: usize = 80;
    pub(super) const FILE_NAME: usize = 84;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Record {
    pub(super) action: u32,
    pub(super) attributes: u32,
    /// Zero when the file system supplies no ID.
    pub(super) file_id: u64,
    pub(super) name: Vec<u16>,
}

pub(super) fn records(buffer: &[u8]) -> Option<Vec<Record>> {
    let u32_at = |at: usize| -> Option<u32> {
        let bytes = buffer.get(at..at.checked_add(4)?)?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    };
    let u64_at = |at: usize| -> Option<u64> {
        let bytes = buffer.get(at..at.checked_add(8)?)?;
        Some(u64::from_le_bytes(bytes.try_into().ok()?))
    };
    let mut out = Vec::new();
    let mut at = 0usize;
    loop {
        let next = u32_at(at + field::NEXT_ENTRY_OFFSET)? as usize;
        let len = u32_at(at + field::FILE_NAME_LENGTH)? as usize;
        let name_at = at + field::FILE_NAME;
        let name = buffer.get(name_at..name_at.checked_add(len)?)?;
        out.push(Record {
            action: u32_at(at + field::ACTION)?,
            attributes: u32_at(at + field::FILE_ATTRIBUTES)?,
            file_id: u64_at(at + field::FILE_ID)?,
            name: name
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_le_bytes(*pair))
                .collect(),
        });
        if next == 0 {
            return Some(out);
        }
        at = at.checked_add(next)?;
    }
}

/// Explicit old/new names are consecutive. Cross-directory moves can overlap on a volume.
/// Across directories Windows reports removal and addition with the same file ID.
#[derive(Debug, Default)]
pub(super) struct Pairing {
    last: u32,
    old_name: Option<u32>,
    removed: HashMap<u64, u32>,
    /// Removal time, file id and cookie in arrival order, including already completed moves.
    order: VecDeque<(Instant, u64, u32)>,
}

impl Pairing {
    /// Zero means "no pair" to the hub.
    fn cookie(&mut self) -> u32 {
        self.last = self.last.wrapping_add(1).max(1);
        self.last
    }

    fn expire(&mut self, now: Instant) {
        while let Some(&(at, id, cookie)) = self.order.front()
            && (now.duration_since(at) >= MOVE_WAIT || self.order.len() > MAX_CHANGES)
        {
            self.order.pop_front();
            // The file may have moved again since this removal.
            if self.removed.get(&id) == Some(&cookie) {
                self.removed.remove(&id);
            }
        }
    }

    fn remove(&mut self, id: u64, now: Instant) -> u32 {
        let cookie = self.cookie();
        self.removed.insert(id, cookie);
        self.order.push_back((now, id, cookie));
        self.expire(now);
        cookie
    }
}

fn lost<K>(key: K) -> RawEvent<K> {
    RawEvent::Rescan {
        key,
        rel: PathBuf::new(),
    }
}

/// No rename may span a gap in the event stream.
pub(super) fn translate<K: Copy>(
    key: K,
    buffer: &[u8],
    pairing: &mut Pairing,
    now: Instant,
    out: &mut Vec<RawEvent<K>>,
) {
    let Some(records) = records(buffer) else {
        *pairing = Pairing::default();
        out.push(lost(key));
        return;
    };
    pairing.expire(now);
    for record in records {
        let old_name = pairing.old_name.take();
        let rel = wide_name(&record.name);
        if rel.components().next().is_none() {
            continue;
        }
        let is_dir =
            record.attributes & ATTRIBUTE_DIRECTORY != 0 && record.attributes & ATTRIBUTE_REPARSE_POINT == 0;
        let (change, cookie) = match record.action {
            action::ADDED => match pairing.removed.remove(&record.file_id) {
                Some(cookie) => (EntryChange::MovedTo, cookie),
                None => (EntryChange::Created, 0),
            },
            action::REMOVED if record.file_id != 0 => {
                (EntryChange::MovedFrom, pairing.remove(record.file_id, now))
            }
            action::REMOVED => (EntryChange::Removed, 0),
            // A directory's write time follows its entries, which report themselves.
            action::MODIFIED if is_dir => (EntryChange::Metadata, 0),
            action::MODIFIED => (EntryChange::Modified, 0),
            action::RENAMED_OLD_NAME => {
                let cookie = pairing.cookie();
                pairing.old_name = Some(cookie);
                (EntryChange::MovedFrom, cookie)
            }
            // The hub times out unmatched moves from delivery. Consecutive records
            // can reach it together even when the reads were far apart.
            action::RENAMED_NEW_NAME => match old_name {
                Some(cookie) => (EntryChange::MovedTo, cookie),
                None => (EntryChange::Created, 0),
            },
            _ => continue,
        };
        out.push(RawEvent::Path {
            key,
            rel,
            change,
            is_dir,
            cookie,
        });
    }
}

/// Preserve unpaired surrogates in Windows file names.
#[cfg(windows)]
fn wide_name(name: &[u16]) -> PathBuf {
    use std::os::windows::ffi::OsStringExt;
    PathBuf::from(std::ffi::OsString::from_wide(name))
}

#[cfg(all(test, not(windows)))]
fn wide_name(name: &[u16]) -> PathBuf {
    PathBuf::from(String::from_utf16_lossy(name).replace('\\', "/"))
}

#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "directory reads and completion ports have no safe wrapper; the calls are confined here"
)]
mod backend {
    use std::collections::{BTreeMap, HashMap};
    use std::io;
    use std::path::{Component, Path, PathBuf, Prefix};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use parking_lot::{Condvar, Mutex};
    use tokio::sync::mpsc;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_DELETE_PENDING, ERROR_INVALID_FUNCTION,
        ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, ERROR_NOTIFY_ENUM_DIR, ERROR_OPERATION_ABORTED,
        GetLastError, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
        FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_DIR_NAME,
        FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SECURITY,
        FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        ReadDirectoryChangesExW, ReadDirectoryNotifyExtendedInformation,
    };
    use windows_sys::Win32::System::IO::{
        CancelIoEx, CreateIoCompletionPort, GetQueuedCompletionStatus, OVERLAPPED, PostQueuedCompletionStatus,
    };
    use windows_sys::Win32::System::Threading::INFINITE;

    use super::super::engine::{AddError, EntryChange, EventSource, RawEvent, Shape, Watcher};
    use super::{Pairing, lost, translate};
    use crate::ipc::windows::wide;

    /// Limit each turn so a flood cannot starve commands and deadlines.
    const MAX_EVENTS: usize = 4096;

    /// Records need 8-byte alignment. On a busy drive even 256 KiB often overflows.
    const BUFFER_WORDS: usize = 1024 * 1024 / 8;

    /// Network reads are limited to 64 KiB.
    const SHARE_BUFFER_WORDS: usize = 64 * 1024 / 8;

    fn buffer_words(volume: &Path) -> usize {
        match volume.components().next() {
            Some(Component::Prefix(prefix))
                if matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..)) =>
            {
                SHARE_BUFFER_WORDS
            }
            _ => BUFFER_WORDS,
        }
    }

    const FILTER: u32 = FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_DIR_NAME
        | FILE_NOTIFY_CHANGE_ATTRIBUTES
        | FILE_NOTIFY_CHANGE_SIZE
        | FILE_NOTIFY_CHANGE_LAST_WRITE
        | FILE_NOTIFY_CHANGE_CREATION
        | FILE_NOTIFY_CHANGE_SECURITY;

    const QUIT: usize = 0;

    const CLOSE_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

    /// Keep the watch boxed until completion, even after cancellation. The kernel holds
    /// pointers to its buffer and OVERLAPPED.
    struct Watch {
        overlapped: OVERLAPPED,
        buffer: Box<[u64]>,
        dir: HANDLE,
        volume: PathBuf,
        /// Canonical paths relative to the volume. Aliases can name the same directory.
        roots: BTreeMap<PathBuf, Vec<u64>>,
        pairing: Pairing,
        stopping: bool,
    }

    impl Drop for Watch {
        fn drop(&mut self) {
            // SAFETY: the handle is the watch's own, its read no longer running.
            unsafe { CloseHandle(self.dir) };
        }
    }

    // SAFETY: a watch's handle and buffer are used by whoever holds the map's lock, or by the kernel while
    // its read runs.
    unsafe impl Send for Watch {}

    impl Watch {
        fn open(volume: PathBuf, port: HANDLE, key: u64) -> Result<Box<Self>, AddError> {
            let name = wide(volume.as_os_str());
            // SAFETY: `name` is NUL-terminated; the handle is closed by the watch.
            let handle = unsafe {
                CreateFileW(
                    name.as_ptr(),
                    FILE_LIST_DIRECTORY,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                    std::ptr::null_mut(),
                )
            };
            if handle == INVALID_HANDLE_VALUE {
                let err = io::Error::last_os_error();
                return Err(if err.kind() == io::ErrorKind::NotFound {
                    AddError::Missing
                } else {
                    AddError::Other(err)
                });
            }
            let watch = Box::new(Watch {
                overlapped: OVERLAPPED::default(),
                buffer: vec![0u64; buffer_words(&volume)].into_boxed_slice(),
                dir: handle,
                volume,
                roots: BTreeMap::new(),
                pairing: Pairing::default(),
                stopping: false,
            });
            let port_key = usize::try_from(key).map_err(|_| AddError::NoRoom)?;
            // SAFETY: the handle is open for overlapped I/O and the port is the watcher's; the key names
            // the watch.
            if unsafe { CreateIoCompletionPort(handle, port, port_key, 0) }.is_null() {
                return Err(AddError::Other(io::Error::last_os_error()));
            }
            Ok(watch)
        }

        /// Overflow affects every root on this volume. Losing an ancestor affects every root below it.
        fn route(&self, event: RawEvent<u64>, out: &mut Vec<RawEvent<u64>>) {
            let RawEvent::Path {
                rel,
                change,
                is_dir,
                cookie,
                ..
            } = event
            else {
                out.extend(self.roots.values().flatten().map(|&key| lost(key)));
                return;
            };
            for ancestor in rel.ancestors() {
                if let Some(keys) = self.roots.get(ancestor)
                    && let Ok(suffix) = rel.strip_prefix(ancestor)
                {
                    for &key in keys {
                        if !suffix.as_os_str().is_empty() {
                            out.push(RawEvent::Path {
                                key,
                                rel: suffix.to_owned(),
                                change,
                                is_dir,
                                cookie,
                            });
                        } else if is_dir && change == EntryChange::Metadata {
                            out.push(RawEvent::OwnMetadata { key });
                        }
                    }
                }
            }
            if is_dir && matches!(change, EntryChange::Removed | EntryChange::MovedFrom) {
                for (_, keys) in self
                    .roots
                    .range(rel.clone()..)
                    .take_while(|(root, _)| root.starts_with(&rel))
                {
                    out.extend(keys.iter().map(|&key| RawEvent::Gone { key }));
                }
            }
        }

        fn read(&mut self) -> io::Result<()> {
            self.overlapped = OVERLAPPED::default();
            let len = u32::try_from(self.buffer.len() * 8).unwrap_or(u32::MAX);
            // SAFETY: the handle is open for overlapped reads and tied to the port; the buffer and the
            // overlapped structure live in the boxed watch until the port hands this read back.
            let started = unsafe {
                ReadDirectoryChangesExW(
                    self.dir,
                    self.buffer.as_mut_ptr().cast(),
                    len,
                    1,
                    FILTER,
                    std::ptr::null_mut(),
                    &raw mut self.overlapped,
                    None,
                    ReadDirectoryNotifyExtendedInformation,
                )
            };
            if started == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        fn stop(&mut self) {
            if !self.stopping {
                self.stopping = true;
                // SAFETY: the handle and the overlapped structure are the running read's.
                unsafe { CancelIoEx(self.dir, &raw const self.overlapped) };
            }
        }
    }

    struct Shared {
        port: HANDLE,
        watches: Mutex<HashMap<u64, Box<Watch>>>,
        closed: Condvar,
        // Only the completion thread holds the channel open. Its exit must reach Events::next.
        sender: mpsc::WeakUnboundedSender<RawEvent<u64>>,
        flushed: Mutex<usize>,
        delivered: Condvar,
    }

    // SAFETY: the port is a kernel handle any thread may use; the rest is synchronized.
    unsafe impl Send for Shared {}
    // SAFETY: as above.
    unsafe impl Sync for Shared {}

    impl Drop for Shared {
        fn drop(&mut self) {
            // SAFETY: the port is the watcher's own, and nobody waits on it any more.
            unsafe { CloseHandle(self.port) };
        }
    }

    pub(in super::super) struct Rdcw {
        shared: Arc<Shared>,
        next: AtomicU64,
        events: Events,
    }

    #[derive(Clone)]
    pub(in super::super) struct Events {
        receiver: Arc<Mutex<mpsc::UnboundedReceiver<RawEvent<u64>>>>,
    }

    impl Rdcw {
        pub(in super::super) fn new() -> io::Result<(Rdcw, Events)> {
            // SAFETY: a new port, no file yet.
            let port = unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, std::ptr::null_mut(), 0, 1) };
            if port.is_null() {
                return Err(io::Error::last_os_error());
            }
            let (sender, receiver) = mpsc::unbounded_channel();
            let events = Events {
                receiver: Arc::new(Mutex::new(receiver)),
            };
            let shared = Arc::new(Shared {
                port,
                watches: Mutex::new(HashMap::new()),
                closed: Condvar::new(),
                sender: sender.downgrade(),
                flushed: Mutex::new(0),
                delivered: Condvar::new(),
            });
            let thread = Arc::clone(&shared);
            ned_base::thread::builder()
                .name("ned-watch-rdcw".to_owned())
                .spawn(move || run(&thread, &sender))?;
            let watcher = Rdcw {
                shared,
                next: AtomicU64::new(1),
                events: events.clone(),
            };
            Ok((watcher, events))
        }

        fn wait_for_marker(&self) -> bool {
            let Ok(marker) = usize::try_from(self.next.fetch_add(1, Ordering::Relaxed)) else {
                return false;
            };
            // SAFETY: the port is open. A null overlapped distinguishes a marker from a read.
            if unsafe { PostQueuedCompletionStatus(self.shared.port, 0, marker, std::ptr::null()) } == 0 {
                return false;
            }
            let mut seen = self.shared.flushed.lock();
            !self
                .shared
                .delivered
                .wait_while_for(&mut seen, |key| *key != marker, CLOSE_WAIT)
                .timed_out()
        }
    }

    impl Drop for Rdcw {
        fn drop(&mut self) {
            // SAFETY: the port is open while `shared` lives.
            unsafe { PostQueuedCompletionStatus(self.shared.port, 0, QUIT, std::ptr::null()) };
        }
    }

    impl Watcher for Rdcw {
        type Key = u64;

        fn shape(&self) -> Shape {
            Shape::RecursiveRoot
        }

        fn flush(&self) {
            if self.shared.watches.lock().is_empty() {
                return;
            }
            // A completion already queued can precede a change still buffered on
            // the directory handle. Re-arming that read queues the buffered changes
            // behind the first marker. The second marker follows those completions.
            if let Some(sender) = self.shared.sender.upgrade()
                && !(0..2).all(|_| self.wait_for_marker())
            {
                let _ = sender.send(RawEvent::Overflow);
            }
        }

        fn drain(&self, out: &mut Vec<RawEvent<u64>>) {
            let mut receiver = self.events.receiver.lock();
            for _ in 0..receiver.len() {
                if let Ok(event) = receiver.try_recv() {
                    out.push(event);
                }
            }
        }

        fn add(&self, dir: &Path, follow: bool) -> Result<u64, AddError> {
            let meta = std::fs::symlink_metadata(dir).map_err(|_| AddError::Missing)?;
            if meta.file_type().is_symlink() && !follow {
                return Err(AddError::Other(io::Error::from(io::ErrorKind::InvalidInput)));
            }
            if !dir.is_dir() {
                return Err(AddError::Missing);
            }
            let real = std::fs::canonicalize(dir).map_err(|_| AddError::Missing)?;
            let volume = real.ancestors().last().ok_or(AddError::Missing)?;
            let relative = real
                .strip_prefix(volume)
                .map_err(|_| AddError::Missing)?
                .to_owned();
            let key = self.next.fetch_add(1, Ordering::Relaxed);
            let mut watches = self.shared.watches.lock();
            if let Some(watch) = watches.values_mut().find(|w| !w.stopping && w.volume == volume) {
                watch.roots.entry(relative).or_default().push(key);
                return Ok(key);
            }
            let mut watch = Watch::open(volume.to_owned(), self.shared.port, key)?;
            watch.roots.entry(relative).or_default().push(key);
            if let Err(err) = watch.read() {
                // FAT and some shares reject extended records, so the hub must poll.
                let unsupported = [
                    ERROR_INVALID_PARAMETER,
                    ERROR_INVALID_FUNCTION,
                    ERROR_NOT_SUPPORTED,
                ]
                .iter()
                .any(|code| err.raw_os_error() == Some(code.cast_signed()));
                return Err(AddError::Other(if unsupported {
                    io::Error::new(io::ErrorKind::Unsupported, err)
                } else {
                    err
                }));
            }
            watches.insert(key, watch);
            Ok(key)
        }

        fn remove(&self, key: u64) {
            let mut watches = self.shared.watches.lock();
            let mut closing = None;
            for (&id, watch) in watches.iter_mut().filter(|(_, w)| !w.stopping) {
                watch.roots.retain(|_, keys| {
                    keys.retain(|&k| k != key);
                    !keys.is_empty()
                });
                if watch.roots.is_empty() {
                    watch.stop();
                    closing = Some(id);
                    break;
                }
            }
            // Only the last subscriber releases the volume handle. The completion key
            // belongs to the first subscriber, which can already have gone away.
            if let Some(id) = closing {
                self.shared.closed.wait_while_for(
                    &mut watches,
                    |watches| watches.contains_key(&id),
                    CLOSE_WAIT,
                );
            }
        }
    }

    fn run(shared: &Shared, sender: &mpsc::UnboundedSender<RawEvent<u64>>) {
        let mut quitting = false;
        loop {
            if quitting && shared.watches.lock().is_empty() {
                return;
            }
            let (mut bytes, mut port_key) = (0u32, 0usize);
            let mut overlapped = std::ptr::null_mut::<OVERLAPPED>();
            // SAFETY: the port is open while `shared` lives; the outputs are valid.
            let ok = unsafe {
                GetQueuedCompletionStatus(
                    shared.port,
                    &raw mut bytes,
                    &raw mut port_key,
                    &raw mut overlapped,
                    INFINITE,
                )
            };
            // SAFETY: reads the calling thread's last error, which the call set when it failed.
            let error = if ok == 0 { unsafe { GetLastError() } } else { 0 };
            if overlapped.is_null() {
                if ok == 0 {
                    // The port itself failed, so no more completions can arrive.
                    return;
                }
                if port_key == QUIT {
                    quitting = true;
                    shared.watches.lock().values_mut().for_each(|watch| watch.stop());
                } else {
                    *shared.flushed.lock() = port_key;
                    shared.delivered.notify_one();
                }
                continue;
            }
            let key = port_key as u64;
            let mut out = Vec::new();
            let mut watches = shared.watches.lock();
            let Some(watch) = watches.get_mut(&key) else {
                continue;
            };
            if watch.stopping {
                watches.remove(&key);
                shared.closed.notify_all();
                continue;
            }
            let ready = if matches!(error, ERROR_NOTIFY_ENUM_DIR | ERROR_OPERATION_ABORTED)
                || (error == 0 && bytes == 0)
            {
                watch.route(lost(key), &mut out);
                // A zero-byte read or unexpected abort can signal overflow. Reopen by name
                // to detect deletion and discard any incomplete rename.
                Watch::open(watch.volume.clone(), shared.port, key).map(|mut fresh| {
                    fresh.roots = std::mem::take(&mut watch.roots);
                    *watch = fresh;
                })
            } else if error != 0 {
                Err(AddError::Other(io::Error::from_raw_os_error(error.cast_signed())))
            } else {
                let len = (bytes as usize).min(watch.buffer.len() * 8);
                // SAFETY: the buffer is initialized memory of at least `len` bytes, which the read filled.
                let filled = unsafe { std::slice::from_raw_parts(watch.buffer.as_ptr().cast::<u8>(), len) };
                let mut paths = Vec::new();
                translate(
                    key,
                    filled,
                    &mut watch.pairing,
                    std::time::Instant::now(),
                    &mut paths,
                );
                for path in paths {
                    watch.route(path, &mut out);
                }
                Ok(())
            };
            if let Err(failure) = ready.and_then(|()| watch.read().map_err(AddError::Other)) {
                let gone = match failure {
                    AddError::Missing => true,
                    // Windows can report access denied while a directory awaits deletion.
                    AddError::Other(err) => matches!(
                        err.raw_os_error().map(i32::cast_unsigned),
                        Some(ERROR_ACCESS_DENIED | ERROR_DELETE_PENDING)
                    ),
                    AddError::NoRoom => false,
                };
                for &key in watch.roots.values().flatten() {
                    out.push(if gone {
                        RawEvent::Gone { key }
                    } else {
                        RawEvent::Dropped { key }
                    });
                }
                watches.remove(&key);
            }
            drop(watches);
            for event in out {
                let _ = sender.send(event);
            }
        }
    }

    impl EventSource for Events {
        type Key = u64;

        async fn next(&mut self, out: &mut Vec<RawEvent<u64>>) -> io::Result<()> {
            let count =
                std::future::poll_fn(|cx| self.receiver.lock().poll_recv_many(cx, out, MAX_EVENTS)).await;
            if count == 0 {
                return Err(io::Error::other("the directory reads are gone"));
            }
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use std::mem::offset_of;
        use std::path::{Path, PathBuf};
        use std::time::Duration;

        use windows_sys::Win32::Storage::FileSystem::FILE_NOTIFY_EXTENDED_INFORMATION as Info;

        use super::super::super::engine::{EventSource, RawEvent, Watcher};
        use super::super::field;
        use super::Rdcw;

        fn events_of(events: &mut super::Events) -> Vec<RawEvent<u64>> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap();
            let mut out = Vec::new();
            runtime.block_on(async {
                while let Ok(result) =
                    tokio::time::timeout(Duration::from_millis(500), events.next(&mut out)).await
                {
                    result.expect("directory event source");
                }
            });
            out
        }

        #[tokio::test]
        async fn completion_thread_exit_is_visible_while_the_watcher_is_alive() {
            let (watcher, mut events) = Rdcw::new().unwrap();
            // SAFETY: the watcher owns the open port. QUIT stops a thread with no watches.
            let posted = unsafe {
                super::PostQueuedCompletionStatus(watcher.shared.port, 0, super::QUIT, std::ptr::null())
            };
            assert_ne!(posted, 0);
            let mut out = Vec::new();
            let result = tokio::time::timeout(Duration::from_secs(5), events.next(&mut out)).await;
            assert!(matches!(result, Ok(Err(_))));
        }

        #[test]
        fn the_record_layout_is_windows_own() {
            assert_eq!(offset_of!(Info, NextEntryOffset), field::NEXT_ENTRY_OFFSET);
            assert_eq!(offset_of!(Info, Action), field::ACTION);
            assert_eq!(offset_of!(Info, FileAttributes), field::FILE_ATTRIBUTES);
            assert_eq!(offset_of!(Info, FileId), field::FILE_ID);
            assert_eq!(offset_of!(Info, FileNameLength), field::FILE_NAME_LENGTH);
            assert_eq!(offset_of!(Info, FileName), field::FILE_NAME);
        }

        #[test]
        fn an_aborted_live_read_rescans_and_resumes_every_root_of_its_volume() {
            let fixture = crate::test_tools::Scratch::new("watch-abort").unwrap();
            let dirs = ["one", "two"].map(|name| fixture.join(name));
            for dir in &dirs {
                std::fs::create_dir(dir).unwrap();
            }
            let (watcher, mut events) = Rdcw::new().unwrap();
            let keys = dirs.each_ref().map(|dir| watcher.add(dir, false).unwrap());
            // A directory read on its own stands in for a second drive.
            let drive = fixture.join("drive");
            std::fs::create_dir(&drive).unwrap();
            let elsewhere = watcher.next.fetch_add(1, super::Ordering::Relaxed);
            let mut other = super::Watch::open(drive.clone(), watcher.shared.port, elsewhere).unwrap();
            other.roots.insert(PathBuf::new(), vec![elsewhere]);
            other.read().unwrap();
            watcher.shared.watches.lock().insert(elsewhere, other);
            // Abort a live read without asking the watcher to stop. Other drive traffic
            // may already have completed the read by the time we take the lock.
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                let mut watches = watcher.shared.watches.lock();
                let watch = watches.get_mut(&keys[0]).unwrap();
                // SAFETY: the watch owns both the directory handle and the read's storage.
                if unsafe { super::CancelIoEx(watch.dir, &raw const watch.overlapped) } != 0 {
                    break;
                }
                drop(watches);
                assert!(std::time::Instant::now() < deadline, "no outstanding read");
                std::thread::yield_now();
            }
            let seen = events_of(&mut events);
            for key in keys {
                assert!(seen.contains(&super::lost(key)), "{seen:?}");
            }
            assert!(
                !seen.contains(&super::lost(elsewhere)) && !seen.contains(&RawEvent::Overflow),
                "the other drive lost nothing: {seen:?}"
            );
            for dir in dirs.iter().chain([&drive]) {
                std::fs::write(dir.join("after"), "").unwrap();
            }
            let seen = events_of(&mut events);
            for key in keys.into_iter().chain([elsewhere]) {
                assert!(
                    seen.iter().any(|event| matches!(event,
                        RawEvent::Path { key: k, rel, .. } if *k == key && rel == Path::new("after")
                    )),
                    "{seen:?}"
                );
                watcher.remove(key);
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Use the name length as the file ID, or prefix the name with `0:` for a missing ID.
    fn buffer(records: &[(u32, u32, &str)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (n, (action, attributes, name)) in records.iter().enumerate() {
            let (name, id_less) = name
                .strip_prefix("0:")
                .map_or((*name, false), |name| (name, true));
            let name: Vec<u16> = name.encode_utf16().collect();
            let start = out.len();
            let padded = (field::FILE_NAME + name.len() * 2).div_ceil(8) * 8;
            out.resize(start + padded, 0);
            let next = if n + 1 == records.len() { 0 } else { padded };
            let mut put = |at: usize, value: usize| {
                let value = u32::try_from(value).unwrap();
                out[start + at..start + at + 4].copy_from_slice(&value.to_le_bytes());
            };
            put(field::NEXT_ENTRY_OFFSET, next);
            put(field::ACTION, *action as usize);
            put(field::FILE_ATTRIBUTES, *attributes as usize);
            put(field::FILE_NAME_LENGTH, name.len() * 2);
            put(field::FILE_ID, if id_less { 0 } else { name.len() });
            for (i, unit) in name.iter().enumerate() {
                let at = start + field::FILE_NAME + 2 * i;
                out[at..at + 2].copy_from_slice(&unit.to_le_bytes());
            }
        }
        out
    }

    fn translated(reads: &[&[(u32, u32, &str)]]) -> Vec<RawEvent<u8>> {
        let mut pairing = Pairing::default();
        let mut out = Vec::new();
        let now = Instant::now();
        for read in reads {
            translate(7, &buffer(read), &mut pairing, now, &mut out);
        }
        out
    }

    fn path(rel: &str, change: EntryChange, is_dir: bool, cookie: u32) -> RawEvent<u8> {
        RawEvent::Path {
            key: 7,
            rel: wide_name(&rel.encode_utf16().collect::<Vec<_>>()),
            change,
            is_dir,
            cookie,
        }
    }

    const FILE: u32 = 0x20;
    const DIR: u32 = ATTRIBUTE_DIRECTORY;

    pub(in crate::watch) fn split_rename(old: &str, new: &str) -> [Vec<u8>; 2] {
        [
            buffer(&[(action::RENAMED_OLD_NAME, FILE, old)]),
            buffer(&[(action::RENAMED_NEW_NAME, FILE, new)]),
        ]
    }

    #[test]
    fn moves_survive_interleaved_volume_activity_across_reads() {
        let out = translated(&[
            &[(action::REMOVED, DIR, "a\\b")],
            &[
                (action::REMOVED, FILE, "other\\old"),
                (action::ADDED, FILE, "unrelated.txt"),
                (action::MODIFIED, DIR, "other"),
            ],
            &[(action::ADDED, DIR, "new"), (action::ADDED, FILE, "other\\new")],
        ]);
        assert_eq!(
            out,
            [
                path("a\\b", EntryChange::MovedFrom, true, 1),
                path("other\\old", EntryChange::MovedFrom, false, 2),
                path("unrelated.txt", EntryChange::Created, false, 0),
                path("other", EntryChange::Metadata, true, 0),
                path("new", EntryChange::MovedTo, true, 1),
                path("other\\new", EntryChange::MovedTo, false, 2),
            ]
        );
    }

    #[test]
    fn an_expired_or_lost_removal_cannot_claim_a_later_addition() {
        let now = Instant::now();
        let mut pairing = Pairing::default();
        let mut out = Vec::new();
        let removed = buffer(&[(action::REMOVED, FILE, "old")]);
        let added = buffer(&[(action::ADDED, FILE, "new")]);
        translate(7, &removed, &mut pairing, now, &mut out);
        let later = now + MOVE_WAIT;
        translate(7, &added, &mut pairing, later, &mut out);
        translate(7, &removed, &mut pairing, later, &mut out);
        translate(7, &removed[..8], &mut pairing, later, &mut out);
        translate(7, &added, &mut pairing, later, &mut out);
        assert_eq!(
            out,
            [
                path("old", EntryChange::MovedFrom, false, 1),
                path("new", EntryChange::Created, false, 0),
                path("old", EntryChange::MovedFrom, false, 2),
                lost(7),
                path("new", EntryChange::Created, false, 0),
            ]
        );
    }

    #[test]
    fn a_record_past_the_end_is_refused() {
        let mut whole = buffer(&[(action::ADDED, FILE, "a"), (action::ADDED, FILE, "a longer name")]);
        assert_eq!(records(&whole).map(|r| r.len()), Some(2));
        whole.truncate(whole.len() - 8);
        assert_eq!(records(&whole), None);
        assert_eq!(records(&[]), None);
    }
}
