// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Local IPC over Unix-domain sockets or Windows named pipes.

pub mod instance;
#[cfg(unix)]
pub mod unix;
#[cfg(windows)]
pub mod windows;

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::Arc;

#[cfg(unix)]
pub use unix::{
    Listener, LockFile, ReadHalf, Stream, WriteHalf, connect, current_user, euid, exec, link,
    prepare_private_dir, probe, process_alive, remove_endpoint, try_lock,
};
#[cfg(windows)]
pub use windows::{
    Listener, LockFile, ReadHalf, Stream, WriteHalf, connect, current_user, euid, exec, link,
    prepare_private_dir, probe, process_alive, remove_endpoint, try_lock,
};

#[derive(Clone, Debug, Eq)]
pub struct Endpoint {
    name: OsString,
    /// A running primary may have used the directory's exact spelling for its pipe.
    #[cfg(windows)]
    exact_primary: Option<u64>,
}

// Discovery does not change the endpoint's identity.
impl PartialEq for Endpoint {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}

impl Hash for Endpoint {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.name.hash(state);
    }
}

impl Endpoint {
    pub fn named(name: impl Into<OsString>) -> Endpoint {
        Endpoint {
            name: name.into(),
            #[cfg(windows)]
            exact_primary: None,
        }
    }

    pub fn as_os_str(&self) -> &OsStr {
        &self.name
    }

    pub(crate) fn as_path(&self) -> &Path {
        Path::new(&self.name)
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_path().display().fmt(f)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Probe {
    Nobody,
    /// The server's connection queue is full.
    Busy,
    Answers,
}

pub fn answers(endpoint: &Endpoint) -> bool {
    probe(endpoint) == Probe::Answers
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum UserId {
    Uid(u32),
    Sid(Arc<str>),
}

impl fmt::Display for UserId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UserId::Uid(uid) => write!(f, "uid {uid}"),
            UserId::Sid(sid) => write!(f, "SID {sid}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PeerCred {
    /// The peer's user (the effective one on Unix).
    pub user: UserId,
    /// Starting point for the server's ancestry check when the OS supplies a PID.
    pub pid: Option<u32>,
}

impl PeerCred {
    /// The server must reject the connection if this check fails.
    pub fn is_current_user(&self) -> bool {
        current_user().is_some_and(|me| me == self.user)
    }
}
