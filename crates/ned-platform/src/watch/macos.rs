// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! FSEvents coalesces and repeats flags, so check the path on disk before reporting a change.
//! Rename halves have consecutive IDs. The missing path is the old name, even if it comes last.
//! Streams report physical paths (`/var` → `/private/var`).
//! The FSEvents declarations correspond to `notify`'s `fsevent-sys` bindings.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::engine::{EntryChange, RawEvent};
#[cfg(target_os = "macos")]
pub(super) use backend::{FsEvents, name_key};

mod flag {
    pub(super) const MUST_SCAN_SUB_DIRS: u32 = 0x0000_0001;
    pub(super) const USER_DROPPED: u32 = 0x0000_0002;
    pub(super) const KERNEL_DROPPED: u32 = 0x0000_0004;
    pub(super) const ROOT_CHANGED: u32 = 0x0000_0020;
    pub(super) const MOUNT: u32 = 0x0000_0040;
    pub(super) const UNMOUNT: u32 = 0x0000_0080;
    pub(super) const ITEM_CREATED: u32 = 0x0000_0100;
    pub(super) const ITEM_REMOVED: u32 = 0x0000_0200;
    pub(super) const ITEM_INODE_META_MOD: u32 = 0x0000_0400;
    pub(super) const ITEM_RENAMED: u32 = 0x0000_0800;
    pub(super) const ITEM_MODIFIED: u32 = 0x0000_1000;
    pub(super) const ITEM_FINDER_INFO_MOD: u32 = 0x0000_2000;
    pub(super) const ITEM_CHANGE_OWNER: u32 = 0x0000_4000;
    pub(super) const ITEM_XATTR_MOD: u32 = 0x0000_8000;
    pub(super) const ITEM_IS_DIR: u32 = 0x0002_0000;

    pub(super) const DROPPED: u32 = USER_DROPPED | KERNEL_DROPPED;
    pub(super) const RESCAN: u32 = MUST_SCAN_SUB_DIRS | DROPPED | MOUNT | UNMOUNT;
    pub(super) const METADATA: u32 =
        ITEM_INODE_META_MOD | ITEM_FINDER_INFO_MOD | ITEM_CHANGE_OWNER | ITEM_XATTR_MOD;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct StreamEvent {
    pub(super) path: PathBuf,
    pub(super) flags: u32,
    pub(super) id: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Found {
    pub(super) ino: u64,
    pub(super) born: Option<SystemTime>,
    /// Setting mtime before birth also moves birth back, as with `cp -p`.
    pub(super) modified: Option<SystemTime>,
}

/// After eviction a later write may look like another creation.
const MADE_MAX: usize = 1 << 16;

/// A creation flag can persist across writes. Remember the inode to distinguish replacements.
pub(super) struct Seen {
    since: SystemTime,
    made: HashMap<PathBuf, u64>,
}

impl Seen {
    pub(super) fn new(since: SystemTime) -> Self {
        Seen {
            since,
            made: HashMap::new(),
        }
    }

    /// The initial rescan covers older files. Matching birth and modification times can
    /// indicate a new copy with preserved timestamps.
    fn arrived(&mut self, path: &Path, found: Found, by_birth: bool) -> bool {
        if self.made.get(path) == Some(&found.ino)
            || (by_birth
                && found
                    .born
                    .is_some_and(|born| born < self.since && found.modified != Some(born)))
        {
            return false;
        }
        self.reported(path, found);
        true
    }

    fn reported(&mut self, path: &Path, found: Found) {
        if self.made.len() >= MADE_MAX {
            self.made.clear();
        }
        self.made.insert(path.to_path_buf(), found.ino);
    }
}

pub(super) fn translate<K: Copy>(
    key: K,
    root: &Path,
    events: &[StreamEvent],
    seen: &mut Seen,
    stat: impl Fn(&Path) -> Option<Found>,
    out: &mut Vec<RawEvent<K>>,
) {
    let mut next = 0;
    while let Some(event) = events.get(next) {
        next += 1;
        let flags = event.flags;
        if flags & flag::ROOT_CHANGED != 0 {
            out.push(RawEvent::Gone { key });
            continue;
        }
        if flags & flag::RESCAN != 0 {
            if let Some(rel) = scan_path(root, event) {
                out.push(RawEvent::Rescan { key, rel });
            }
            continue;
        }
        let Some(rel) = below(root, &event.path) else {
            if event.path == root && flags & flag::METADATA != 0 {
                out.push(RawEvent::OwnMetadata { key });
            }
            continue;
        };
        let is_dir = flags & flag::ITEM_IS_DIR != 0;
        let path = |rel: &Path, change, cookie| RawEvent::Path {
            key,
            rel: rel.to_path_buf(),
            change,
            is_dir,
            cookie,
        };
        // One event can cover both a directory's removal and its replacement.
        let arrival = if is_dir && flags & (flag::ITEM_RENAMED | flag::ITEM_REMOVED) != 0 {
            path(rel, EntryChange::MovedTo, (event.id as u32).max(1))
        } else {
            path(rel, EntryChange::Created, 0)
        };
        let found = stat(&event.path);
        if flags & flag::ITEM_RENAMED != 0 {
            let pair = events.get(next).filter(|other| {
                other.flags & flag::ITEM_RENAMED != 0
                    && other.flags & (flag::RESCAN | flag::ROOT_CHANGED) == 0
                    && other.id == event.id.wrapping_add(1)
            });
            let other = pair.and_then(|other| Some((other, below(root, &other.path)?, stat(&other.path))));
            if let Some((other, other_rel, other_found)) = other
                && found.is_some() != other_found.is_some()
            {
                let ((from, old), (to, new)) = if found.is_some() {
                    ((other_rel, &other.path), (rel, &event.path))
                } else {
                    ((rel, &event.path), (other_rel, &other.path))
                };
                seen.made.remove(old);
                if let Some(arrived) = found.or(other_found) {
                    seen.reported(new, arrived);
                }
                // The low half of the id: two pairs that wait at once never share it.
                let cookie = (event.id as u32).max(1);
                out.push(path(from, EntryChange::MovedFrom, cookie));
                out.push(path(to, EntryChange::MovedTo, cookie));
                next += 1;
                continue;
            }
            if found.is_some_and(|file| seen.arrived(&event.path, file, false)) {
                out.push(arrival);
                continue;
            }
            // A repeated move flag on a known file falls through to its other changes.
        }
        let Some(found) = found else {
            seen.made.remove(&event.path);
            out.push(path(rel, EntryChange::Removed, 0));
            continue;
        };
        let before = out.len();
        // Removed and made again within the latency is a new file too.
        if flags & (flag::ITEM_CREATED | flag::ITEM_REMOVED) != 0 && seen.arrived(&event.path, found, true) {
            out.push(arrival);
        }
        if flags & flag::ITEM_MODIFIED != 0 {
            out.push(path(rel, EntryChange::Modified, 0));
        }
        if flags & flag::METADATA != 0 {
            out.push(path(rel, EntryChange::Metadata, 0));
        }
        // Even repeated flags can signal a new write.
        if out.len() == before {
            out.push(path(rel, EntryChange::Modified, 0));
        }
    }
}

/// A dropped event with an unusable path requires a scan of the whole stream.
fn scan_path(root: &Path, event: &StreamEvent) -> Option<PathBuf> {
    match event.path.strip_prefix(root) {
        Ok(rel)
            if rel
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_))) =>
        {
            Some(rel.to_owned())
        }
        _ if !event.path.as_os_str().is_empty() && root.starts_with(&event.path) => Some(PathBuf::new()),
        _ if event.flags & flag::DROPPED != 0 => Some(PathBuf::new()),
        _ => None,
    }
}

fn below<'a>(root: &Path, path: &'a Path) -> Option<&'a Path> {
    path.strip_prefix(root)
        .ok()
        .filter(|rel| rel.components().next().is_some())
}

#[cfg(target_os = "macos")]
#[allow(
    unsafe_code,
    reason = "FSEvents and CoreFoundation have no safe binding in the dependency set"
)]
mod backend {
    use std::collections::HashMap;
    use std::ffi::{CStr, c_char, c_void};
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant, SystemTime};

    use parking_lot::{Condvar, Mutex};
    use tokio::sync::Notify;

    use super::super::engine::{AddError, EventSource, RawEvent, Shape, Watcher};
    use super::{Found, Seen, StreamEvent, translate};

    /// Limit each turn so a flood cannot starve commands and deadlines.
    const MAX_EVENTS: usize = 4096;

    const LATENCY: f64 = 0.05;

    /// The FSEvents and CoreFoundation calls (`<CoreServices/FSEvents.h>`, `<CoreFoundation/…>`).
    #[allow(non_snake_case, non_upper_case_globals, reason = "Apple's names")]
    mod ffi {
        use std::ffi::{c_char, c_void};

        pub(super) type CFIndex = isize;
        pub(super) type Stream = *mut c_void;

        #[repr(C)]
        pub(super) struct CFRange {
            pub(super) location: CFIndex,
            pub(super) length: CFIndex,
        }

        pub(super) const ENCODING_UTF8: u32 = 0x0800_0100;
        pub(super) const COMPARE_CASE_INSENSITIVE: usize = 1;
        pub(super) const NORMALIZATION_FORM_D: CFIndex = 0;
        pub(super) const SINCE_NOW: u64 = u64::MAX;
        /// `kFSEventStreamCreateFlagNoDefer | WatchRoot | FileEvents`.
        pub(super) const CREATE_FLAGS: u32 = 0x02 | 0x04 | 0x10;

        #[repr(C)]
        pub(super) struct Context {
            pub(super) version: CFIndex,
            pub(super) info: *mut c_void,
            pub(super) retain: Option<extern "C" fn(*const c_void) -> *const c_void>,
            pub(super) release: Option<extern "C" fn(*const c_void)>,
            pub(super) copy_description: Option<extern "C" fn(*const c_void) -> *const c_void>,
        }

        pub(super) type Callback = extern "C" fn(
            stream: *const c_void,
            info: *mut c_void,
            count: usize,
            paths: *mut c_void,
            flags: *const u32,
            ids: *const u64,
        );

        #[link(name = "CoreServices", kind = "framework")]
        unsafe extern "C" {
            pub(super) fn FSEventStreamCreate(
                allocator: *const c_void,
                callback: Callback,
                context: *const Context,
                paths: *const c_void,
                since: u64,
                latency: f64,
                flags: u32,
            ) -> Stream;
            pub(super) fn FSEventStreamSetDispatchQueue(stream: Stream, queue: *mut c_void);
            pub(super) fn FSEventStreamStart(stream: Stream) -> u8;
            pub(super) fn FSEventStreamFlushSync(stream: Stream);
            pub(super) fn FSEventStreamStop(stream: Stream);
            pub(super) fn FSEventStreamInvalidate(stream: Stream);
            pub(super) fn FSEventStreamRelease(stream: Stream);
        }

        /// `CFArrayCallBacks`, only ever passed by address.
        #[repr(C)]
        pub(super) struct ArrayCallBacks {
            _opaque: [u8; 0],
        }

        #[link(name = "CoreFoundation", kind = "framework")]
        unsafe extern "C" {
            pub(super) static kCFTypeArrayCallBacks: ArrayCallBacks;
            pub(super) fn CFStringCreateWithBytes(
                allocator: *const c_void,
                bytes: *const u8,
                len: CFIndex,
                encoding: u32,
                external: u8,
            ) -> *const c_void;
            pub(super) fn CFStringCreateMutable(allocator: *const c_void, capacity: CFIndex) -> *mut c_void;
            pub(super) fn CFStringAppendCharacters(s: *mut c_void, chars: *const u16, len: CFIndex);
            pub(super) fn CFStringNormalize(s: *mut c_void, form: CFIndex);
            pub(super) fn CFStringFold(s: *mut c_void, flags: usize, locale: *const c_void);
            pub(super) fn CFStringGetLength(s: *const c_void) -> CFIndex;
            pub(super) fn CFStringGetCharacters(s: *const c_void, range: CFRange, chars: *mut u16);
            pub(super) fn CFArrayCreate(
                allocator: *const c_void,
                values: *const *const c_void,
                count: CFIndex,
                callbacks: *const c_void,
            ) -> *const c_void;
            pub(super) fn CFRelease(object: *const c_void);
        }

        unsafe extern "C" {
            pub(super) fn dispatch_queue_create(label: *const c_char, attr: *mut c_void) -> *mut c_void;
            pub(super) fn dispatch_release(object: *mut c_void);
        }
    }

    /// Screen unresolved names only. The volume decides which spellings match.
    pub(in crate::watch) fn name_key(name: &std::ffi::OsStr) -> Option<Vec<u16>> {
        let mut chars: Vec<_> = name.to_str()?.encode_utf16().collect();
        // SAFETY: the mutable string stays here. Both buffers have the given UTF-16 length.
        // A null locale folds without a language preference.
        unsafe {
            let string = ffi::CFStringCreateMutable(std::ptr::null(), 0);
            if string.is_null() {
                return None;
            }
            ffi::CFStringAppendCharacters(string, chars.as_ptr(), chars.len() as ffi::CFIndex);
            ffi::CFStringNormalize(string, ffi::NORMALIZATION_FORM_D);
            ffi::CFStringFold(string, ffi::COMPARE_CASE_INSENSITIVE, std::ptr::null());
            ffi::CFStringNormalize(string, ffi::NORMALIZATION_FORM_D);
            let length = ffi::CFStringGetLength(string);
            chars.resize(length as usize, 0);
            ffi::CFStringGetCharacters(string, ffi::CFRange { location: 0, length }, chars.as_mut_ptr());
            ffi::CFRelease(string);
        }
        Some(chars)
    }

    #[derive(Default)]
    struct Queue {
        events: Mutex<Vec<RawEvent<u64>>>,
        ready: Notify,
    }

    struct Context {
        key: u64,
        root: PathBuf,
        seen: Mutex<Seen>,
        queue: Arc<Queue>,
        fence: Option<Arc<Fenced>>,
    }

    struct Fenced {
        prefix: String,
        last: Mutex<u64>,
        advanced: Condvar,
    }

    impl Fenced {
        fn record(&self, n: u64) {
            let mut last = self.last.lock();
            if n > *last {
                *last = n;
                self.advanced.notify_all();
            }
        }
        fn reached(&self, n: u64, deadline: Instant) -> bool {
            let mut last = self.last.lock();
            while *last < n {
                if self.advanced.wait_until(&mut last, deadline).timed_out() {
                    return *last >= n;
                }
            }
            true
        }
    }

    /// `FSEventStreamFlushSync` only flushes events the service has read. Once the fence
    /// stream sees a later file creation, the service has read the earlier events too.
    struct Fence {
        dir: PathBuf,
        stream: Stream,
        fenced: Arc<Fenced>,
        next: u64,
    }

    const FENCE_LIMIT: Duration = Duration::from_secs(2);

    impl Fence {
        fn new(queue: &Arc<Queue>) -> io::Result<Fence> {
            static FENCES: AtomicU64 = AtomicU64::new(0);
            let dir = std::fs::canonicalize(std::env::temp_dir())?;
            let n = FENCES.fetch_add(1, Ordering::Relaxed);
            let fenced = Arc::new(Fenced {
                prefix: format!("ned-watch-fence-{}-{n}-", std::process::id()),
                last: Mutex::new(0),
                advanced: Condvar::new(),
            });
            let context = Box::new(Context {
                key: 0,
                root: dir.clone(),
                seen: Mutex::new(Seen::new(SystemTime::now())),
                queue: Arc::clone(queue),
                fence: Some(Arc::clone(&fenced)),
            });
            let stream = start(&dir, context)?;
            Ok(Fence {
                dir,
                stream,
                fenced,
                next: 0,
            })
        }

        fn pass(&mut self) -> bool {
            self.next += 1;
            let file = self.dir.join(format!("{}{}", self.fenced.prefix, self.next));
            if std::fs::File::create_new(&file).is_err() {
                return false;
            }
            let deadline = Instant::now() + FENCE_LIMIT;
            // SAFETY: a started stream on its own dispatch queue. Its callback signals later events.
            unsafe { ffi::FSEventStreamFlushSync(self.stream.stream) };
            let reached = self.fenced.reached(self.next, deadline);
            let _ = std::fs::remove_file(&file);
            reached
        }
    }

    struct Stream {
        stream: ffi::Stream,
        started: bool,
        queue: *mut c_void,
    }

    // SAFETY: a stream is started, stopped and released only on the hub's thread, which owns the watcher;
    // FSEvents runs its callbacks on the stream's own queue.
    unsafe impl Send for Stream {}

    impl Drop for Stream {
        fn drop(&mut self) {
            // SAFETY: the stream was scheduled on `queue`; stopping and invalidating it ends its callbacks, and
            // the last release frees its context through `release_context`.
            unsafe {
                if self.started {
                    ffi::FSEventStreamStop(self.stream);
                }
                ffi::FSEventStreamInvalidate(self.stream);
                ffi::FSEventStreamRelease(self.stream);
                ffi::dispatch_release(self.queue);
            }
        }
    }

    pub(in super::super) struct FsEvents {
        streams: Mutex<HashMap<u64, Stream>>,
        next: AtomicU64,
        queue: Arc<Queue>,
        fence: Mutex<Option<Fence>>,
    }

    pub(in super::super) struct Events {
        queue: Arc<Queue>,
    }

    impl FsEvents {
        pub(in super::super) fn new() -> (FsEvents, Events) {
            let queue = Arc::new(Queue::default());
            let watcher = FsEvents {
                streams: Mutex::new(HashMap::new()),
                next: AtomicU64::new(1),
                queue: Arc::clone(&queue),
                fence: Mutex::new(None),
            };
            (watcher, Events { queue })
        }
    }

    impl Watcher for FsEvents {
        type Key = u64;

        fn shape(&self) -> Shape {
            Shape::RecursiveRoot
        }

        fn add(&self, dir: &Path, follow: bool) -> Result<u64, AddError> {
            let meta = std::fs::symlink_metadata(dir).map_err(|_| AddError::Missing)?;
            if meta.file_type().is_symlink() && !follow {
                return Err(AddError::Other(io::Error::from(io::ErrorKind::InvalidInput)));
            }
            let root = std::fs::canonicalize(dir).map_err(|_| AddError::Missing)?;
            if !root.is_dir() {
                return Err(AddError::Missing);
            }
            let key = self.next.fetch_add(1, Ordering::Relaxed);
            let context = Box::new(Context {
                key,
                root: root.clone(),
                // Before the stream starts: a file born after this may be new to it.
                seen: Mutex::new(Seen::new(SystemTime::now())),
                queue: Arc::clone(&self.queue),
                fence: None,
            });
            let stream = start(&root, context).map_err(AddError::Other)?;
            self.streams.lock().insert(key, stream);
            Ok(key)
        }

        fn remove(&self, key: u64) {
            self.streams.lock().remove(&key);
        }

        fn drain(&self, out: &mut Vec<RawEvent<u64>>) {
            out.append(&mut self.queue.events.lock());
        }

        /// If the fence fails, rescan to cover the uncertain interval.
        fn flush(&self) {
            if self.streams.lock().is_empty() {
                return;
            }
            let mut fence = self.fence.lock();
            if fence.is_none() {
                *fence = Fence::new(&self.queue)
                    .inspect_err(
                        |err| tracing::debug!(target: "ned_platform", "the flushes have no fence: {err}"),
                    )
                    .ok();
            }
            if !fence.as_mut().is_some_and(Fence::pass) {
                self.queue.events.lock().push(RawEvent::Overflow);
            }
            for stream in self.streams.lock().values() {
                // SAFETY: a started stream, on its own queue; the callback takes no lock of the watcher's.
                unsafe { ffi::FSEventStreamFlushSync(stream.stream) };
            }
        }
    }

    fn start(root: &Path, context: Box<Context>) -> io::Result<Stream> {
        let bytes = root.as_os_str().as_bytes();
        let len =
            ffi::CFIndex::try_from(bytes.len()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let info = Box::into_raw(context).cast::<c_void>();
        let context = ffi::Context {
            version: 0,
            info,
            retain: None,
            release: Some(release_context),
            copy_description: None,
        };
        // SAFETY: the CoreFoundation objects are made, handed to FSEventStreamCreate (which retains what it
        // keeps) and released here; `context` is copied by the call, and its `info` is freed by
        // `release_context` once the stream is released, or below when no stream was made.
        unsafe {
            let path =
                ffi::CFStringCreateWithBytes(std::ptr::null(), bytes.as_ptr(), len, ffi::ENCODING_UTF8, 0);
            if path.is_null() {
                release_context(info);
                return Err(io::Error::from(io::ErrorKind::InvalidInput));
            }
            let paths = ffi::CFArrayCreate(
                std::ptr::null(),
                &raw const path,
                1,
                (&raw const ffi::kCFTypeArrayCallBacks).cast(),
            );
            ffi::CFRelease(path);
            if paths.is_null() {
                release_context(info);
                return Err(io::Error::other("CFArrayCreate failed"));
            }
            let stream = ffi::FSEventStreamCreate(
                std::ptr::null(),
                callback,
                &raw const context,
                paths,
                ffi::SINCE_NOW,
                LATENCY,
                ffi::CREATE_FLAGS,
            );
            ffi::CFRelease(paths);
            if stream.is_null() {
                release_context(info);
                return Err(io::Error::other("FSEventStreamCreate failed"));
            }
            let queue = ffi::dispatch_queue_create(c"ned.watch.fsevents".as_ptr(), std::ptr::null_mut());
            ffi::FSEventStreamSetDispatchQueue(stream, queue);
            let mut stream = Stream {
                stream,
                queue,
                started: false,
            };
            if ffi::FSEventStreamStart(stream.stream) == 0 {
                return Err(io::Error::other("FSEventStreamStart failed"));
            }
            stream.started = true;
            Ok(stream)
        }
    }

    extern "C" fn release_context(info: *const c_void) {
        // SAFETY: `info` is the `Box<Context>` `start` leaked, released once.
        drop(unsafe { Box::from_raw(info.cast_mut().cast::<Context>()) });
    }

    extern "C" fn callback(
        _stream: *const c_void,
        info: *mut c_void,
        count: usize,
        paths: *mut c_void,
        flags: *const u32,
        ids: *const u64,
    ) {
        // SAFETY: FSEvents passes the context's `info` (a live `Context` until the stream's release) and
        // `count` C strings, flags and ids (no `kFSEventStreamCreateFlagUseCFTypes`).
        let (context, events) = unsafe {
            let context = &*info.cast::<Context>();
            let paths = std::slice::from_raw_parts(paths.cast::<*const c_char>(), count);
            let flags = std::slice::from_raw_parts(flags, count);
            let ids = std::slice::from_raw_parts(ids, count);
            let events: Vec<StreamEvent> = paths
                .iter()
                .zip(flags)
                .zip(ids)
                .map(|((path, flags), id)| StreamEvent {
                    path: PathBuf::from(std::ffi::OsStr::from_bytes(CStr::from_ptr(*path).to_bytes())),
                    flags: *flags,
                    id: *id,
                })
                .collect();
            (context, events)
        };
        if let Some(fenced) = &context.fence {
            for event in &events {
                let number = event
                    .path
                    .file_name()
                    .and_then(|name| name.to_str()?.strip_prefix(fenced.prefix.as_str()));
                if let Some(n) = number.and_then(|n| n.parse().ok()) {
                    fenced.record(n);
                }
            }
            return;
        }
        let mut out = Vec::new();
        translate(
            context.key,
            &context.root,
            &events,
            &mut context.seen.lock(),
            |path| {
                let meta = path.symlink_metadata().ok()?;
                Some(Found {
                    ino: meta.ino(),
                    born: meta.created().ok(),
                    modified: meta.modified().ok(),
                })
            },
            &mut out,
        );
        if !out.is_empty() {
            context.queue.events.lock().append(&mut out);
            context.queue.ready.notify_one();
        }
    }

    impl EventSource for Events {
        type Key = u64;

        async fn next(&mut self, out: &mut Vec<RawEvent<u64>>) -> io::Result<()> {
            loop {
                {
                    let mut events = self.queue.events.lock();
                    if !events.is_empty() {
                        let n = events.len().min(MAX_EVENTS);
                        out.extend(events.drain(..n));
                        return Ok(());
                    }
                }
                // A notification that came after the queue was emptied above is kept for this wait.
                self.queue.ready.notified().await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    const ROOT: &str = "/private/tmp/w";

    fn event(rel: &str, flags: u32, id: u64) -> StreamEvent {
        StreamEvent {
            path: Path::new(ROOT).join(rel),
            flags,
            id,
        }
    }

    fn translated(events: &[StreamEvent], present: &[&str]) -> Vec<RawEvent<u8>> {
        let files: Vec<(&str, Found)> = (0u64..)
            .zip(present)
            .map(|(ino, rel)| {
                (
                    *rel,
                    Found {
                        ino,
                        born: None,
                        modified: None,
                    },
                )
            })
            .collect();
        translated_after(&mut Seen::new(SystemTime::now()), events, &files)
    }

    fn translated_after(
        seen: &mut Seen,
        events: &[StreamEvent],
        present: &[(&str, Found)],
    ) -> Vec<RawEvent<u8>> {
        let present: BTreeMap<PathBuf, Found> = present
            .iter()
            .map(|(rel, found)| (Path::new(ROOT).join(rel), *found))
            .collect();
        let mut out = Vec::new();
        translate(
            7,
            Path::new(ROOT),
            events,
            seen,
            |path| present.get(path).copied(),
            &mut out,
        );
        out
    }

    fn path(rel: &str, change: EntryChange, is_dir: bool, cookie: u32) -> RawEvent<u8> {
        RawEvent::Path {
            key: 7,
            rel: PathBuf::from(rel),
            change,
            is_dir,
            cookie,
        }
    }

    #[test]
    fn coalesced_flags_are_read_against_what_exists() {
        let events = [
            event("a/new", flag::ITEM_CREATED | flag::ITEM_MODIFIED, 1),
            event(
                "a/gone",
                flag::ITEM_CREATED | flag::ITEM_MODIFIED | flag::ITEM_REMOVED,
                2,
            ),
            event("b", flag::ITEM_IS_DIR | flag::ITEM_CREATED, 3),
            event("c", flag::ITEM_REMOVED | flag::ITEM_CREATED, 4),
            event("d", flag::ITEM_XATTR_MOD, 5),
        ];
        let out = translated(&events, &["a/new", "b", "c", "d"]);
        assert_eq!(
            out,
            [
                path("a/new", EntryChange::Created, false, 0),
                path("a/new", EntryChange::Modified, false, 0),
                path("a/gone", EntryChange::Removed, false, 0),
                path("b", EntryChange::Created, true, 0),
                path("c", EntryChange::Created, false, 0),
                path("d", EntryChange::Metadata, false, 0),
            ]
        );
    }

    #[test]
    fn the_halves_of_a_rename_pair_by_consecutive_ids() {
        let events = [
            event("old", flag::ITEM_RENAMED, 40),
            event("dir/new", flag::ITEM_RENAMED, 41),
            event("x2", flag::ITEM_RENAMED, 50),
            event("x1", flag::ITEM_RENAMED, 51),
            event("came", flag::ITEM_RENAMED, 60),
            event("went", flag::ITEM_RENAMED, 70),
        ];
        let out = translated(&events, &["dir/new", "x2", "came"]);
        assert_eq!(
            out,
            [
                path("old", EntryChange::MovedFrom, false, 40),
                path("dir/new", EntryChange::MovedTo, false, 40),
                path("x1", EntryChange::MovedFrom, false, 50),
                path("x2", EntryChange::MovedTo, false, 50),
                path("came", EntryChange::Created, false, 0),
                path("went", EntryChange::Removed, false, 0),
            ]
        );
    }

    #[test]
    fn incomplete_history_keeps_the_stream_and_the_named_path() {
        let rescan = |rel: &str| RawEvent::Rescan {
            key: 7,
            rel: rel.into(),
        };
        for flags in [
            flag::MUST_SCAN_SUB_DIRS,
            flag::USER_DROPPED,
            flag::KERNEL_DROPPED,
            flag::MUST_SCAN_SUB_DIRS | flag::USER_DROPPED,
            flag::MOUNT,
            flag::UNMOUNT,
        ] {
            assert_eq!(
                translated(&[event("src/deep", flags, 1), event("", flags, 2)], &[]),
                [rescan("src/deep"), rescan("")]
            );
            for path in ["/private/tmp", "/"] {
                assert_eq!(translated(&[event(path, flags, 1)], &[]), [rescan("")]);
            }
        }
        for path in ["", "/private/tmp/other", "/private/tmp/w/../other", "relative"] {
            let at = |flags| StreamEvent {
                path: path.into(),
                flags,
                id: 1,
            };
            assert!(translated(&[at(flag::MUST_SCAN_SUB_DIRS)], &[]).is_empty());
            for flags in [
                flag::USER_DROPPED,
                flag::KERNEL_DROPPED | flag::MUST_SCAN_SUB_DIRS,
            ] {
                assert_eq!(translated(&[at(flags)], &[]), [rescan("")]);
            }
        }
    }
}
