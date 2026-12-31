// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Lua and ned-api expose these snake_case names as `err.kind` and `error.data.kind`.

use std::fmt;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    NotFound,
    PermissionDenied,
    UserRejected,
    /// The resource is in use (a lock, a running job); retrying later may succeed.
    Busy,
    Timeout,
    /// The operation was cancelled through its token.
    Cancelled,
    Quit,
    /// Retrying without changing the state will fail again.
    Conflict,
    TooLarge,
    Unsupported,
    Protocol,
    Io,
    ReadOnly,
    InvalidArgument,
    /// The editor was entered while it was already borrowed.
    Reentrant,
    Internal,
    /// An error raised deliberately by user code.
    User,
}

impl ErrorKind {
    pub const ALL: [ErrorKind; 17] = [
        ErrorKind::NotFound,
        ErrorKind::PermissionDenied,
        ErrorKind::UserRejected,
        ErrorKind::Busy,
        ErrorKind::Timeout,
        ErrorKind::Cancelled,
        ErrorKind::Quit,
        ErrorKind::Conflict,
        ErrorKind::TooLarge,
        ErrorKind::Unsupported,
        ErrorKind::Protocol,
        ErrorKind::Io,
        ErrorKind::ReadOnly,
        ErrorKind::InvalidArgument,
        ErrorKind::Reentrant,
        ErrorKind::Internal,
        ErrorKind::User,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            ErrorKind::NotFound => "not_found",
            ErrorKind::PermissionDenied => "permission_denied",
            ErrorKind::UserRejected => "user_rejected",
            ErrorKind::Busy => "busy",
            ErrorKind::Timeout => "timeout",
            ErrorKind::Cancelled => "cancelled",
            ErrorKind::Quit => "quit",
            ErrorKind::Conflict => "conflict",
            ErrorKind::TooLarge => "too_large",
            ErrorKind::Unsupported => "unsupported",
            ErrorKind::Protocol => "protocol",
            ErrorKind::Io => "io",
            ErrorKind::ReadOnly => "read_only",
            ErrorKind::InvalidArgument => "invalid_argument",
            ErrorKind::Reentrant => "reentrant",
            ErrorKind::Internal => "internal",
            ErrorKind::User => "user",
        }
    }

    pub fn from_name(name: &str) -> Option<ErrorKind> {
        Self::ALL.into_iter().find(|k| k.as_str() == name)
    }

    pub fn of_io(err: &std::io::Error) -> ErrorKind {
        use std::io::ErrorKind as Io;
        match err.kind() {
            Io::NotFound => ErrorKind::NotFound,
            Io::PermissionDenied => ErrorKind::PermissionDenied,
            Io::TimedOut => ErrorKind::Timeout,
            Io::AlreadyExists => ErrorKind::Conflict,
            Io::WouldBlock | Io::ResourceBusy => ErrorKind::Busy,
            Io::InvalidInput | Io::InvalidData | Io::InvalidFilename => ErrorKind::InvalidArgument,
            Io::ReadOnlyFilesystem => ErrorKind::ReadOnly,
            Io::FileTooLarge | Io::StorageFull | Io::QuotaExceeded => ErrorKind::TooLarge,
            Io::Unsupported => ErrorKind::Unsupported,
            _ => ErrorKind::Io,
        }
    }
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub trait Kinded {
    fn kind(&self) -> ErrorKind;
}

impl Kinded for std::io::Error {
    fn kind(&self) -> ErrorKind {
        ErrorKind::of_io(self)
    }
}
