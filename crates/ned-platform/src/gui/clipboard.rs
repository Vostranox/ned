// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Share one smithay-clipboard on Wayland because Hyprland delivers a selection to
//! only one device per client. Data-control works without focus. Elsewhere use
//! per-thread arboard clipboards because macOS requires thread affinity.

use std::cell::RefCell;
use std::sync::Arc;
use std::time::Instant;

use ned_display::{ClipError, ClipSelection, WriteOpts};
use winit::event_loop::OwnedDisplayHandle;

use super::keeper::Take;

/// A platform clipboard for use only on `ned-clip` and its reader threads. Reads can block until
/// the selection's owner answers.
pub trait PlatformClipboard: Send + Sync {
    /// `kept` identifies a keeper copy even when the backend converts line endings.
    fn load(
        &self,
        selection: ClipSelection,
        deadline: Instant,
        kept: Option<&str>,
    ) -> Result<String, ClipError>;

    /// Encoded picture bytes from the clipboard, never the primary selection.
    fn load_image(&self, _deadline: Instant) -> Result<Vec<u8>, ClipError> {
        Err(ClipError::Empty)
    }

    fn store(&self, selection: ClipSelection, text: Arc<str>, opts: WriteOpts) -> Result<(), ClipError>;

    /// `None` also covers backends that cannot determine ownership.
    fn owned(&self, _selection: ClipSelection) -> Option<String> {
        None
    }

    /// For [`Take::Held`], wait for source cancellation because the keeper serves identical
    /// text. On error the keeper may already serve some copies.
    /// Exclude masked copies so the keeper cannot serve them after exit.
    fn keep(&self, _copies: Vec<(ClipSelection, String)>, _take: Take) -> Result<(), ClipError> {
        Err(ClipError::Unavailable)
    }

    /// Release after idle readers stop. The last arboard drop triggers X11 handover.
    fn release(&self, _hand_over: bool) {}
}

pub struct ClipboardSource(Source);

enum Source {
    #[cfg(target_os = "linux")]
    Wayland(Arc<wayland::Clipboard>),
    Arboard,
}

impl std::fmt::Debug for ClipboardSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self.0 {
            #[cfg(target_os = "linux")]
            Source::Wayland(_) => "wayland",
            Source::Arboard => "arboard",
        };
        f.debug_tuple("ClipboardSource").field(&kind).finish()
    }
}

impl ClipboardSource {
    /// Create on the UI thread before the first focus event. Without data-control,
    /// Wayland writes need the seat listener's input serial.
    pub fn new(display: OwnedDisplayHandle) -> ClipboardSource {
        #[cfg(target_os = "linux")]
        if let Some(clipboard) = wayland::Clipboard::new(display.clone()) {
            return ClipboardSource(Source::Wayland(Arc::new(clipboard)));
        }
        let _ = display;
        ClipboardSource(Source::Arboard)
    }

    pub fn open(&self) -> Result<Box<dyn PlatformClipboard>, ClipError> {
        match &self.0 {
            #[cfg(target_os = "linux")]
            Source::Wayland(clipboard) => Ok(Box::new(wayland::Shared::new(Arc::clone(clipboard)))),
            Source::Arboard => {
                with_arboard(|_| Ok(()))?;
                Ok(Box::new(Arboard))
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod wayland {
    use std::ffi::c_void;
    use std::io::{self, Read};
    use std::os::fd::AsRawFd;
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use crossbeam_channel::RecvTimeoutError;
    use ned_base::{Role, spawn_named};
    use ned_display::{ClipError, ClipSelection, WriteOpts};
    use parking_lot::Mutex;
    use raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
    use smithay_clipboard::Selection;
    use winit::event_loop::OwnedDisplayHandle;
    use wl_clipboard_rs::{copy, paste};

    use super::PlatformClipboard;
    use crate::gui::keeper::{self, Keepers, Take, copy_type, paste_type};

    const CANCELLED_EVERY: Duration = Duration::from_millis(5);

    /// Leave time for a paste queued behind this write within its 400 ms deadline.
    const WRITE_LIMIT: Duration = Duration::from_millis(250);

    const APPLIED_EVERY: Duration = Duration::from_millis(2);

    const TRANSFER_LIMIT: usize = 64 << 20;

    /// smithay-clipboard with the connection it runs on. Field order matters: the clipboard (and its
    /// worker thread) goes before the handle that keeps the connection open.
    pub(super) struct Clipboard {
        clipboard: smithay_clipboard::Clipboard,
        _display: OwnedDisplayHandle,
    }

    impl Clipboard {
        #[allow(
            unsafe_code,
            reason = "smithay-clipboard takes winit's wl_display as a raw pointer"
        )]
        pub(super) fn new(display: OwnedDisplayHandle) -> Option<Clipboard> {
            let RawDisplayHandle::Wayland(handle) = display.display_handle().ok()?.as_raw() else {
                return None;
            };
            let pointer: *mut c_void = handle.display.as_ptr();
            // SAFETY: `pointer` is the `wl_display` of winit's connection, and `display` (a clone of that
            // connection) is kept beside the clipboard and dropped after it, so the display stays valid
            // for as long as the clipboard and its worker thread live.
            let clipboard = unsafe { smithay_clipboard::Clipboard::new(pointer) };
            Some(Clipboard {
                clipboard,
                _display: display,
            })
        }
    }

    pub(super) struct Shared {
        clipboard: Arc<Clipboard>,
        data_control: DataControl,
        served: Arc<Served>,
        keepers: Mutex<Keepers>,
    }

    impl Shared {
        pub(super) fn new(clipboard: Arc<Clipboard>) -> Shared {
            Shared {
                clipboard,
                data_control: DataControl::offered(),
                served: Arc::default(),
                keepers: Mutex::new(Keepers::default()),
            }
        }

        /// Wait for cancellation of both sources within the keeper's original budget.
        fn wait_for_keeper(&self, selections: &[ClipSelection], deadline: Instant) -> Result<(), ClipError> {
            let selections = selections.to_owned();
            let clipboard = Arc::clone(&self.clipboard);
            let served = Arc::clone(&self.served);
            wait_until_released(deadline, move || {
                selections.iter().any(|selection| {
                    served.serves(*selection)
                        || match selection {
                            ClipSelection::Clipboard => clipboard.clipboard.holds(),
                            ClipSelection::Primary => clipboard.clipboard.holds_primary(),
                        }
                })
            })
        }
    }

    fn wait_until_released(
        deadline: Instant,
        holds: impl Fn() -> bool + Send + 'static,
    ) -> Result<(), ClipError> {
        let (send, recv) = crossbeam_channel::bounded(1);
        // A compositor may stall even the ownership query on smithay's worker.
        spawn_named("ned-clip-release".to_owned(), Role::Clipboard, move || {
            while Instant::now() < deadline {
                if !holds() {
                    let _ = send.send(());
                    return;
                }
                thread::sleep(CANCELLED_EVERY);
            }
        })
        .map_err(|err| ClipError::Platform(err.to_string()))?;
        recv.recv_deadline(deadline).map_err(|_| {
            ClipError::Platform(
                "the compositor did not hand ned's selections to the keeper in time".to_owned(),
            )
        })
    }

    #[test]
    fn a_blocked_ownership_query_cannot_extend_the_handover() {
        let (tx, rx) = crossbeam_channel::bounded::<()>(1);
        assert!(
            wait_until_released(Instant::now() + Duration::from_millis(10), move || {
                let _ = rx.recv_timeout(Duration::from_secs(1));
                false
            })
            .is_err()
        );
        drop(tx);
    }

    #[derive(Debug, Default)]
    struct Served {
        clipboard: Mutex<Held>,
        primary: Mutex<Held>,
        observer: Observer,
    }

    #[derive(Debug, Default)]
    struct Held {
        copy: u64,
        /// Latest copy whose source lost or never acquired the selection.
        ended: u64,
        text: Option<Arc<str>>,
        /// Data-control cannot tell whether the fallback data device still holds this copy.
        fallback: Option<Arc<str>>,
    }

    impl Held {
        fn start(&mut self) -> u64 {
            self.copy += 1;
            self.text = None;
            self.fallback = None;
            self.copy
        }

        fn current(&self, copy: u64) -> bool {
            self.copy == copy && self.ended < copy
        }

        fn serving(&mut self, copy: u64, text: Arc<str>) {
            if self.current(copy) {
                self.text = Some(text);
            }
        }

        fn end(&mut self, copy: u64) {
            self.ended = self.ended.max(copy);
            if self.copy == copy {
                self.text = None;
            }
        }
    }

    impl Served {
        fn held(&self, selection: ClipSelection) -> &Mutex<Held> {
            match selection {
                ClipSelection::Clipboard => &self.clipboard,
                ClipSelection::Primary => &self.primary,
            }
        }

        fn owned(&self, selection: ClipSelection) -> Option<String> {
            self.held(selection).lock().text.as_deref().map(str::to_owned)
        }

        fn serves(&self, selection: ClipSelection) -> bool {
            self.held(selection).lock().text.is_some()
        }

        /// Wait for the compositor to apply each copy because writes on separate connections
        /// can arrive out of order. Return the text for fallback on failure.
        fn write(
            self: &Arc<Self>,
            selection: ClipSelection,
            text: Arc<str>,
            opts: WriteOpts,
        ) -> Result<(), Arc<str>> {
            let deadline = Instant::now() + WRITE_LIMIT;
            let copy = self.held(selection).lock().start();
            let mark = marker(selection, copy);
            let failure = match self.serve(selection, copy, &text, opts, mark.clone()) {
                Ok(prepared) => match prepared.recv_deadline(deadline) {
                    Ok(Ok(())) => match self.observer.applied(selection, mark, deadline) {
                        Ok(()) => {
                            self.held(selection).lock().serving(copy, text);
                            return Ok(());
                        }
                        Err(err) => err,
                    },
                    Ok(Err(err)) => err,
                    Err(RecvTimeoutError::Timeout) => "the compositor did not answer in time".to_owned(),
                    Err(RecvTimeoutError::Disconnected) => "the serving thread ended".to_owned(),
                },
                Err(err) => err.to_string(),
            };
            tracing::debug!(target: "ned_platform", %failure, "no data-control write; writing through the data device");
            let mut held = self.held(selection).lock();
            held.end(copy);
            held.fallback = Some(Arc::clone(&text));
            Err(text)
        }

        /// The channel signals preparation only. Wait for the MIME marker to confirm ownership.
        fn serve(
            self: &Arc<Self>,
            selection: ClipSelection,
            copy: u64,
            text: &str,
            opts: WriteOpts,
            mark: String,
        ) -> io::Result<crossbeam_channel::Receiver<Result<(), String>>> {
            let sources = vec![
                copy::MimeSource {
                    source: copy::Source::Bytes(text.as_bytes().into()),
                    mime_type: copy::MimeType::Text,
                },
                copy::MimeSource {
                    source: copy::Source::Bytes(Box::default()),
                    mime_type: copy::MimeType::Specific(mark),
                },
            ];
            let (prepared, ready) = crossbeam_channel::bounded(1);
            let served = Arc::clone(self);
            spawn_named("ned-clip-serve".to_owned(), Role::Clipboard, move || {
                // wl-clipboard-rs requires foreground serving on the thread that prepared the copy.
                let mut options = copy::Options::new();
                options
                    .clipboard(copy_type(selection))
                    .foreground(true)
                    .sensitive(opts.exclude_from_history);
                match options.prepare_copy_multi(sources) {
                    // Dropping the queued request before serving prevents a timed-out copy
                    // from overwriting a newer selection.
                    Ok(_) if !served.held(selection).lock().current(copy) => {}
                    Ok(prepared_copy) => {
                        if prepared.send(Ok(())).is_ok()
                            && let Err(err) = prepared_copy.serve()
                        {
                            tracing::debug!(target: "ned_platform", %err, "a data-control copy stopped serving");
                        }
                    }
                    Err(err) => {
                        let _ = prepared.send(Err(err.to_string()));
                    }
                }
                served.held(selection).lock().end(copy);
            })?;
            Ok(ready)
        }
    }

    /// A unique MIME type confirms the compositor applied this particular copy.
    fn marker(selection: ClipSelection, copy: u64) -> String {
        let name = match selection {
            ClipSelection::Clipboard => "clipboard",
            ClipSelection::Primary => "primary",
        };
        format!("application/x-ned-copy;id={}-{name}-{copy}", std::process::id())
    }

    struct Query {
        selection: ClipSelection,
        mark: String,
        deadline: Instant,
        seen: crossbeam_channel::Sender<()>,
    }

    /// The compositor can stall inside a single query. Share one worker and bound its backlog.
    #[derive(Debug, Default)]
    struct Observer(Mutex<Option<crossbeam_channel::Sender<Query>>>);

    impl Observer {
        fn applied(&self, selection: ClipSelection, mark: String, deadline: Instant) -> Result<(), String> {
            self.check(selection, mark, deadline, |selection, mark| {
                paste::get_mime_types(paste_type(selection), paste::Seat::Unspecified)
                    .is_ok_and(|offered| offered.contains(mark))
            })
        }

        fn check(
            &self,
            selection: ClipSelection,
            mark: String,
            deadline: Instant,
            offered: impl Fn(ClipSelection, &str) -> bool + Send + 'static,
        ) -> Result<(), String> {
            let timeout = || "the compositor did not apply the copy in time".to_owned();
            let (seen, answer) = crossbeam_channel::bounded(1);
            let mut worker = self.0.lock();
            if worker.is_none() {
                let (tx, rx) = crossbeam_channel::bounded::<Query>(1);
                spawn_named("ned-clip-check".to_owned(), Role::Clipboard, move || {
                    for query in rx {
                        while Instant::now() < query.deadline {
                            if offered(query.selection, &query.mark) {
                                let _ = query.seen.send(());
                                break;
                            }
                            thread::sleep(APPLIED_EVERY);
                        }
                    }
                })
                .map_err(|err| err.to_string())?;
                *worker = Some(tx);
            }
            worker
                .as_ref()
                .ok_or_else(timeout)?
                .try_send(Query {
                    selection,
                    mark,
                    deadline,
                    seen,
                })
                .map_err(|_| timeout())?;
            drop(worker);
            answer.recv_deadline(deadline).map_err(|_| timeout())
        }
    }

    #[test]
    fn a_blocked_compositor_cannot_accumulate_query_threads() {
        let observer = Observer::default();
        let (tx, rx) = crossbeam_channel::bounded::<()>(1);
        let (started, calls) = crossbeam_channel::unbounded();
        for _ in 0..4 {
            let started = started.clone();
            let rx = rx.clone();
            let result = observer.check(
                ClipSelection::Clipboard,
                String::new(),
                Instant::now() + Duration::from_millis(20),
                move |_, _| {
                    let _ = started.send(());
                    let _ = rx.recv();
                    false
                },
            );
            assert!(result.is_err());
        }
        drop(tx);
        assert!(calls.len() <= 1);
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum DataControl {
        Absent,
        /// The clipboard only (wlr-data-control version 1 has no primary selection).
        Clipboard,
        Both,
    }

    impl DataControl {
        fn offered() -> DataControl {
            match wl_clipboard_rs::utils::is_primary_selection_supported() {
                Ok(true) => DataControl::Both,
                Ok(false) => DataControl::Clipboard,
                Err(err) => {
                    tracing::debug!(target: "ned_platform", %err, "no data-control: the data device reads the clipboard");
                    DataControl::Absent
                }
            }
        }

        fn serves(self, selection: ClipSelection) -> bool {
            match self {
                DataControl::Both => true,
                DataControl::Clipboard => selection == ClipSelection::Clipboard,
                DataControl::Absent => false,
            }
        }
    }

    impl PlatformClipboard for Shared {
        #[expect(
            clippy::disallowed_methods,
            reason = "PlatformClipboard is read only on ned-clip's readers, whose callers give up in time"
        )]
        fn load(
            &self,
            selection: ClipSelection,
            deadline: Instant,
            kept: Option<&str>,
        ) -> Result<String, ClipError> {
            if self.data_control.serves(selection) {
                if kept.is_none()
                    && let Some(text) = self.served.owned(selection)
                {
                    return Ok(text);
                }
                let fallback = self.served.held(selection).lock().fallback.clone();
                let (pipe, mime) = paste::get_contents(
                    paste_type(selection),
                    paste::Seat::Unspecified,
                    paste::MimeType::Text,
                )
                .map_err(|err| paste_error(&err))?;
                return receive(
                    pipe,
                    deadline,
                    mime.starts_with("text/plain"),
                    kept.or(fallback.as_deref()),
                );
            }
            let offer = match selection {
                ClipSelection::Clipboard => self.clipboard.clipboard.load(deadline),
                ClipSelection::Primary => self.clipboard.clipboard.load_primary(deadline),
            };
            match offer.map_err(|err| load_error(&err))? {
                Selection::Owned(text) => Ok(text),
                Selection::Pipe(pipe, plain) => receive(pipe, deadline, plain, None),
            }
        }

        fn load_image(&self, deadline: Instant) -> Result<Vec<u8>, ClipError> {
            let limit = ned_display::clip::MAX_IMAGE_BYTES;
            if self.data_control.serves(ClipSelection::Clipboard) {
                let clipboard = paste_type(ClipSelection::Clipboard);
                let offered = paste::get_mime_types(clipboard, paste::Seat::Unspecified)
                    .map_err(|err| paste_error(&err))?;
                let mime = smithay_clipboard::IMAGE_TYPES
                    .into_iter()
                    .find(|mime| offered.contains(*mime))
                    .ok_or(ClipError::Empty)?;
                let (pipe, _) = paste::get_contents(
                    clipboard,
                    paste::Seat::Unspecified,
                    paste::MimeType::Specific(mime),
                )
                .map_err(|err| paste_error(&err))?;
                return transfer(pipe, deadline, limit);
            }
            match self
                .clipboard
                .clipboard
                .load_image(deadline)
                .map_err(|e| load_error(&e))?
            {
                Selection::Owned(_) => Err(ClipError::Empty),
                Selection::Pipe(pipe, _) => transfer(pipe, deadline, limit),
            }
        }

        fn store(&self, selection: ClipSelection, text: Arc<str>, opts: WriteOpts) -> Result<(), ClipError> {
            let text = if self.data_control.serves(selection) {
                match self.served.write(selection, text, opts) {
                    Ok(()) => return Ok(()),
                    Err(text) => text,
                }
            } else {
                text
            };
            // smithay-clipboard offers no history hint; a store without the keyboard focus is dropped,
            // as Wayland requires.
            match selection {
                ClipSelection::Clipboard => self.clipboard.clipboard.store(&*text),
                ClipSelection::Primary => self.clipboard.clipboard.store_primary(&*text),
            }
            Ok(())
        }

        fn owned(&self, selection: ClipSelection) -> Option<String> {
            self.served.owned(selection).or_else(|| match selection {
                ClipSelection::Clipboard => self.clipboard.clipboard.owned(),
                ClipSelection::Primary => self.clipboard.clipboard.owned_primary(),
            })
        }

        fn keep(&self, copies: Vec<(ClipSelection, String)>, take: Take) -> Result<(), ClipError> {
            let offered = copies.len();
            // The keeper needs data-control even for copies made through the data device.
            let servable: Vec<(ClipSelection, String)> = copies
                .into_iter()
                .filter(|(selection, _)| self.data_control.serves(*selection))
                .collect();
            let selections: Vec<ClipSelection> = servable.iter().map(|(selection, _)| *selection).collect();
            if selections.is_empty() {
                return Err(ClipError::Unavailable);
            }
            let deadline = Instant::now() + keeper::START_LIMIT;
            self.keepers.lock().start(servable, take, deadline)?;
            if take == Take::Held {
                self.wait_for_keeper(&selections, deadline)?;
            }
            if selections.len() < offered {
                return Err(ClipError::Unavailable);
            }
            Ok(())
        }
    }

    /// Only foreign text/plain offers need their CRLF and CR converted to LF. A keeper
    /// or a fallback writer serves our copy on another connection.
    fn receive(
        pipe: impl Read + AsRawFd,
        deadline: Instant,
        plain: bool,
        last: Option<&str>,
    ) -> Result<String, ClipError> {
        let mut bytes = transfer(pipe, deadline, TRANSFER_LIMIT)?;
        if plain {
            if bytes.contains(&b'\r') {
                let mut cr = false;
                bytes.retain_mut(|byte| normalize(&mut cr, byte));
            }
            if let Some(last) = last
                && last.len() <= TRANSFER_LIMIT
                && last.contains('\r')
            {
                let mut cr = false;
                let normalized = last
                    .bytes()
                    .filter_map(|mut byte| normalize(&mut cr, &mut byte).then_some(byte));
                if normalized.eq(bytes.iter().copied()) {
                    return Ok(last.to_owned());
                }
            }
        }
        Ok(String::from_utf8(bytes)
            .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned()))
    }

    fn normalize(cr: &mut bool, byte: &mut u8) -> bool {
        let skip = *cr && *byte == b'\n';
        *cr = *byte == b'\r';
        if *cr {
            *byte = b'\n';
        }
        !skip
    }

    /// Both backends give this reader the only read end. Dropping it stops the sender
    /// even when it never closes the pipe or never pauses between writes.
    #[allow(
        unsafe_code,
        reason = "poll bounds the wait for the next bytes on a Wayland pipe"
    )]
    fn transfer(
        mut pipe: impl Read + AsRawFd,
        deadline: Instant,
        limit: usize,
    ) -> Result<Vec<u8>, ClipError> {
        let mut bytes = Vec::new();
        let mut chunk = [0; 16 * 1024];
        let mut poll = libc::pollfd {
            fd: pipe.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(ClipError::Timeout);
            }
            let ms = i32::try_from(left.as_nanos().div_ceil(1_000_000)).unwrap_or(i32::MAX);
            // SAFETY: poll points to one writable pollfd and the pipe is live throughout the call.
            let ready = unsafe { libc::poll(&raw mut poll, 1, ms) };
            let read = if ready < 0 {
                Err(io::Error::last_os_error())
            } else if ready == 0 || Instant::now() >= deadline {
                return Err(ClipError::Timeout);
            } else {
                let want = chunk.len().min((limit - bytes.len()).saturating_add(1));
                pipe.read(&mut chunk[..want])
            };
            match read {
                Ok(0) => return Ok(bytes),
                Ok(n) => {
                    if bytes.len().checked_add(n).is_none_or(|size| size > limit) {
                        return Err(ClipError::Platform("clipboard transfer too large".into()));
                    }
                    bytes
                        .try_reserve(n)
                        .map_err(|e| ClipError::Platform(e.to_string()))?;
                    bytes.extend_from_slice(&chunk[..n]);
                }
                Err(err) if matches!(err.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) => {}
                Err(err) => return Err(ClipError::Platform(err.to_string())),
            }
        }
    }

    fn paste_error(err: &paste::Error) -> ClipError {
        match err {
            paste::Error::NoSeats | paste::Error::ClipboardEmpty | paste::Error::NoMimeType => {
                ClipError::Empty
            }
            paste::Error::PrimarySelectionUnsupported
            | paste::Error::MissingProtocol { .. }
            | paste::Error::SeatNotFound => ClipError::Unavailable,
            other => ClipError::Platform(other.to_string()),
        }
    }

    /// smithay-clipboard uses a message for empty selections and `NotFound` for missing text.
    fn load_error(err: &io::Error) -> ClipError {
        if err.kind() == io::ErrorKind::TimedOut {
            ClipError::Timeout
        } else if err.kind() == io::ErrorKind::NotFound || err.to_string() == "selection is empty" {
            ClipError::Empty
        } else {
            ClipError::Platform(err.to_string())
        }
    }

    #[cfg(test)]
    mod tests {
        use std::io::Write;

        use super::*;

        #[test]
        fn plain_text_keeps_our_line_endings_and_converts_foreign_offers() {
            let read = |offer: &str, plain, last: Option<&str>| {
                let (pipe, mut owner) = io::pipe().unwrap();
                owner.write_all(offer.as_bytes()).unwrap();
                drop(owner);
                receive(pipe, Instant::now() + Duration::from_secs(1), plain, last).unwrap()
            };
            let ours = "a\r\n\nb\r\n";
            assert_eq!(read(ours, true, Some(ours)), ours);
            assert_eq!(read("a\n\nb\n", true, Some(ours)), ours);
            assert_eq!(read("a\n\nb\n", false, Some(ours)), "a\n\nb\n");
            assert_eq!(read("secret\n", true, Some("secret\r")), "secret\r");
            assert_eq!(read("other\r\nx\r", true, Some(ours)), "other\nx\n");
            assert_eq!(read(ours, true, None), "a\n\nb\n");
        }

        // A child forked by a parallel test can hold the read end until exec.
        #[allow(unsafe_code, reason = "wait for the last reader of the test pipe to close")]
        fn assert_closed(mut owner: io::PipeWriter) {
            let mut poll = libc::pollfd {
                fd: owner.as_raw_fd(),
                events: 0,
                revents: 0,
            };
            // SAFETY: the pollfd is writable and owner keeps its descriptor live.
            assert_eq!(unsafe { libc::poll(&raw mut poll, 1, 1000) }, 1);
            assert_eq!(owner.write(b"x").unwrap_err().kind(), io::ErrorKind::BrokenPipe);
        }

        #[test]
        fn a_transfer_accepts_the_limit_and_closes_an_oversized_offer_without_waiting_for_eof() {
            let (pipe, mut owner) = io::pipe().unwrap();
            owner.write_all(b"abcd").unwrap();
            drop(owner);
            let deadline = Instant::now() + Duration::from_secs(1);
            assert_eq!(transfer(pipe, deadline, 4).unwrap(), b"abcd");

            let (pipe, mut owner) = io::pipe().unwrap();
            owner.write_all(b"abcde").unwrap();
            assert!(matches!(transfer(pipe, deadline, 4), Err(ClipError::Platform(_))));
            assert_closed(owner);
        }

        #[test]
        fn a_stalled_transfer_times_out_and_closes_the_pipe_without_returning_a_prefix() {
            let (pipe, mut owner) = io::pipe().unwrap();
            owner.write_all(b"unfinished").unwrap();
            let deadline = Instant::now() + Duration::from_millis(20);
            assert_eq!(transfer(pipe, deadline, TRANSFER_LIMIT), Err(ClipError::Timeout));
            assert_closed(owner);
            assert_eq!(load_error(&io::ErrorKind::TimedOut.into()), ClipError::Timeout);
        }

        #[test]
        fn a_copy_given_up_on_or_overtaken_is_never_served() {
            let mut held = Held::default();
            let first = held.start();
            assert!(held.current(first), "on its way");
            let second = held.start();
            assert!(
                !held.current(first),
                "a newer copy started: the older source is dropped unserved"
            );
            assert!(held.current(second));
            held.end(second);
            assert!(
                !held.current(second),
                "its write gave up (no answer in time): the late source never takes the selection"
            );
        }
    }
}

thread_local! {
    /// This thread's arboard clipboard, made on its first use.
    static ARBOARD: RefCell<Option<arboard::Clipboard>> = const { RefCell::new(None) };
}

fn with_arboard<T>(f: impl FnOnce(&mut arboard::Clipboard) -> Result<T, ClipError>) -> Result<T, ClipError> {
    ARBOARD.with_borrow_mut(|slot| {
        if slot.is_none() {
            match arboard::Clipboard::new() {
                Ok(clipboard) => *slot = Some(clipboard),
                Err(err) => {
                    tracing::warn!(target: "ned_platform", %err, "no clipboard");
                    return Err(ClipError::Unavailable);
                }
            }
        }
        slot.as_mut().map_or(Err(ClipError::Unavailable), f)
    })
}

struct Arboard;

impl PlatformClipboard for Arboard {
    fn load(&self, selection: ClipSelection, _: Instant, _: Option<&str>) -> Result<String, ClipError> {
        with_arboard(|clipboard| {
            selected_get(clipboard.get(), selection)?
                .text()
                .map_err(|err| arboard_error(&err))
        })
    }

    fn load_image(&self, _: Instant) -> Result<Vec<u8>, ClipError> {
        let image = with_arboard(|clipboard| clipboard.get_image().map_err(|err| arboard_error(&err)))?;
        let too_large = || ClipError::Platform("clipboard image too large".into());
        if image.bytes.len() > 128 << 20 {
            return Err(too_large());
        }
        let width = u32::try_from(image.width).map_err(|_| too_large())?;
        let height = u32::try_from(image.height).map_err(|_| too_large())?;
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        encoder
            .write_header()
            .and_then(|mut writer| {
                writer.write_image_data(&image.bytes)?;
                writer.finish()
            })
            .map_err(|_| ClipError::Platform("cannot encode the clipboard image".into()))?;
        if bytes.len() > ned_display::clip::MAX_IMAGE_BYTES {
            return Err(too_large());
        }
        Ok(bytes)
    }

    fn store(&self, selection: ClipSelection, text: Arc<str>, opts: WriteOpts) -> Result<(), ClipError> {
        with_arboard(|clipboard| {
            let mut set = selected_set(clipboard.set(), selection)?;
            if opts.exclude_from_history {
                set = exclude_from_history(set);
            }
            set.text(&*text).map_err(|err| arboard_error(&err))
        })
    }

    fn release(&self, hand_over: bool) {
        // arboard asks the X11 clipboard manager to take over when the last clipboard drops.
        // Forgetting this one skips that handover when the copy should go with ned.
        match ARBOARD.with_borrow_mut(Option::take) {
            Some(clipboard) if hand_over => drop(clipboard),
            Some(clipboard) => std::mem::forget(clipboard),
            None => {}
        }
    }
}

fn arboard_error(err: &arboard::Error) -> ClipError {
    match err {
        arboard::Error::ContentNotAvailable => ClipError::Empty,
        arboard::Error::ClipboardNotSupported => ClipError::Unavailable,
        other => ClipError::Platform(other.to_string()),
    }
}

#[cfg(target_os = "linux")]
fn selected_get(get: arboard::Get<'_>, selection: ClipSelection) -> Result<arboard::Get<'_>, ClipError> {
    use arboard::GetExtLinux;
    Ok(get.clipboard(linux_kind(selection)))
}

#[cfg(target_os = "linux")]
fn selected_set(set: arboard::Set<'_>, selection: ClipSelection) -> Result<arboard::Set<'_>, ClipError> {
    use arboard::SetExtLinux;
    Ok(set.clipboard(linux_kind(selection)))
}

#[cfg(target_os = "linux")]
fn linux_kind(selection: ClipSelection) -> arboard::LinuxClipboardKind {
    match selection {
        ClipSelection::Clipboard => arboard::LinuxClipboardKind::Clipboard,
        ClipSelection::Primary => arboard::LinuxClipboardKind::Primary,
    }
}

#[cfg(not(target_os = "linux"))]
fn selected_get(get: arboard::Get<'_>, selection: ClipSelection) -> Result<arboard::Get<'_>, ClipError> {
    match selection {
        ClipSelection::Clipboard => Ok(get),
        ClipSelection::Primary => Err(ClipError::Unavailable),
    }
}

#[cfg(not(target_os = "linux"))]
fn selected_set(set: arboard::Set<'_>, selection: ClipSelection) -> Result<arboard::Set<'_>, ClipError> {
    match selection {
        ClipSelection::Clipboard => Ok(set),
        ClipSelection::Primary => Err(ClipError::Unavailable),
    }
}

#[cfg(target_os = "linux")]
fn exclude_from_history(set: arboard::Set<'_>) -> arboard::Set<'_> {
    use arboard::SetExtLinux;
    set.exclude_from_history()
}

#[cfg(target_os = "macos")]
fn exclude_from_history(set: arboard::Set<'_>) -> arboard::Set<'_> {
    use arboard::SetExtApple;
    set.exclude_from_history()
}

#[cfg(target_os = "windows")]
fn exclude_from_history(set: arboard::Set<'_>) -> arboard::Set<'_> {
    use arboard::SetExtWindows;
    set.exclude_from_history()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn exclude_from_history(set: arboard::Set<'_>) -> arboard::Set<'_> {
    set
}
