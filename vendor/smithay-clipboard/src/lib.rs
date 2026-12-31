//! Smithay Clipboard
//!
//! Provides access to the Wayland clipboard for gui applications. The user
//! should have surface around.

#![deny(clippy::all, clippy::if_not_else, clippy::enum_glob_use)]
use std::ffi::c_void;
use std::io::{Error, ErrorKind, Result};
use std::sync::mpsc;
use std::time::Instant;

use sctk::reexports::calloop::channel::{self, Sender};
use sctk::reexports::client::backend::Backend;
use sctk::reexports::client::Connection;

mod mime;
mod state;
mod worker;

pub const IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

/// The reader drains foreign offers with its own size limit and deadline.
pub enum Selection {
    /// This client still serves the original bytes.
    Owned(String),
    /// A receive pipe and whether its MIME type is text/plain.
    Pipe(std::fs::File, bool),
}

/// Access to a Wayland clipboard.
///
/// ned's copy: every load waits on a reply channel of its own, so a `Clipboard` may be shared by threads
/// (it is `Sync`), loads from several of them never take each other's replies, and a store is never
/// queued behind a load that still waits for the selection's owner.
pub struct Clipboard {
    request_sender: Sender<worker::Command>,
    clipboard_thread: Option<std::thread::JoinHandle<()>>,
}

impl Clipboard {
    /// Creates new clipboard which will be running on its own thread with its
    /// own event queue to handle clipboard requests.
    ///
    /// # Safety
    ///
    /// `display` must be a valid `*mut wl_display` pointer, and it must remain
    /// valid for as long as `Clipboard` object is alive.
    pub unsafe fn new(display: *mut c_void) -> Self {
        let backend = unsafe { Backend::from_foreign_display(display.cast()) };
        let connection = Connection::from_backend(backend);

        // Create channel to send data to clipboard thread.
        let (request_sender, rx_chan) = channel::channel();

        let name = String::from("smithay-clipboard");
        let clipboard_thread = worker::spawn(name, connection, rx_chan);

        Self { request_sender, clipboard_thread }
    }

    /// Load clipboard data.
    ///
    /// Loads content from a clipboard on a last observed seat.
    pub fn load(&self, deadline: Instant) -> Result<Selection> {
        self.ask(worker::Command::Load, deadline)
    }

    /// Receive an offered image without passing its bytes through a text conversion.
    pub fn load_image(&self, deadline: Instant) -> Result<Selection> {
        self.ask(worker::Command::LoadImage, deadline)
    }

    /// Store to a clipboard.
    ///
    /// Stores to a clipboard on a last observed seat.
    pub fn store<T: Into<String>>(&self, text: T) {
        let request = worker::Command::Store(text.into());
        let _ = self.request_sender.send(request);
    }

    /// Load primary clipboard data.
    ///
    /// Loads content from a  primary clipboard on a last observed seat.
    pub fn load_primary(&self, deadline: Instant) -> Result<Selection> {
        self.ask(worker::Command::LoadPrimary, deadline)
    }

    /// Sends the load `request` with a reply channel of its own and waits for its reply.
    fn ask(
        &self,
        request: fn(mpsc::Sender<Result<Selection>>) -> worker::Command,
        deadline: Instant,
    ) -> Result<Selection> {
        let (reply_sender, reply_receiver) = mpsc::channel();
        let _ = self.request_sender.send(request(reply_sender));

        match reply_receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(reply) => reply,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(ErrorKind::TimedOut.into()),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(Error::new(ErrorKind::Other, "clipboard is dead."))
            },
        }
    }

    /// The text this clipboard still serves: what the last store put there, as long as no other
    /// client has taken the selection since (the compositor has not cancelled its source). `None` once
    /// another client has, when nothing was stored, or when the clipboard thread is gone.
    ///
    /// ned's addition: at exit ned hands what it still serves to a process that keeps serving it.
    pub fn owned(&self) -> Option<String> {
        self.ask_owned(worker::Command::Owned)
    }

    /// [`Clipboard::owned`] for the primary selection.
    pub fn owned_primary(&self) -> Option<String> {
        self.ask_owned(worker::Command::OwnedPrimary)
    }

    /// Whether this clipboard still serves the clipboard: [`Clipboard::owned`] without its text.
    ///
    /// ned's addition: ned's exit waits until the process it handed its text to replaced it.
    pub fn holds(&self) -> bool {
        self.ask_owned(worker::Command::Holds)
    }

    /// [`Clipboard::holds`] for the primary selection.
    pub fn holds_primary(&self) -> bool {
        self.ask_owned(worker::Command::HoldsPrimary)
    }

    /// Sends the ownership `request` with a reply channel of its own and waits for its reply; the
    /// default (nothing held) once the clipboard thread is gone.
    fn ask_owned<T: Default>(&self, request: fn(mpsc::Sender<T>) -> worker::Command) -> T {
        let (reply_sender, reply_receiver) = mpsc::channel();
        let _ = self.request_sender.send(request(reply_sender));
        reply_receiver.recv().unwrap_or_default()
    }

    /// Store to a primary clipboard.
    ///
    /// Stores to a primary clipboard on a last observed seat.
    pub fn store_primary<T: Into<String>>(&self, text: T) {
        let request = worker::Command::StorePrimary(text.into());
        let _ = self.request_sender.send(request);
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        // Shutdown smithay-clipboard.
        let _ = self.request_sender.send(worker::Command::Exit);
        if let Some(clipboard_thread) = self.clipboard_thread.take() {
            let _ = clipboard_thread.join();
        }
    }
}
