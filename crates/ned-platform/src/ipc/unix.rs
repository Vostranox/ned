// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Unix-domain sockets must be 0600 in a user-owned 0700 directory.

#![allow(
    unsafe_code,
    reason = "geteuid(2), kill(2) and a connect(2) that never waits have no safe wrapper; the calls are confined here"
)]

use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

use tokio::net::{UnixListener, UnixSocket, UnixStream};

use super::{Endpoint, PeerCred, Probe, UserId};

pub type ReadHalf = tokio::net::unix::OwnedReadHalf;

pub type WriteHalf = tokio::net::unix::OwnedWriteHalf;

#[derive(Debug)]
pub struct Listener {
    inner: UnixListener,
}

impl Listener {
    /// Requires a tokio runtime.
    pub fn bind(endpoint: &Endpoint) -> io::Result<Listener> {
        let path = endpoint.as_path();
        let inner = UnixListener::bind(path)?;
        fs::set_permissions(path, Permissions::from_mode(0o600))?;
        Ok(Listener { inner })
    }

    pub async fn accept(&self) -> io::Result<(Stream, PeerCred)> {
        let (stream, cred) = loop {
            let (stream, _) = self.inner.accept().await?;
            match stream.peer_cred() {
                // A probe closes at once. macOS can no longer tell us who connected.
                Err(err) if err.kind() == io::ErrorKind::NotConnected => continue,
                cred => break (stream, cred?),
            }
        };
        let pid = cred.pid().and_then(|pid| u32::try_from(pid).ok());
        let user = UserId::Uid(cred.uid());
        Ok((Stream(stream), PeerCred { user, pid }))
    }
}

#[derive(Debug)]
pub struct Stream(UnixStream);

impl Stream {
    pub fn into_split(self) -> (ReadHalf, WriteHalf) {
        self.0.into_split()
    }
}

/// Check the server's UID because another user could have created the socket directory
/// in shared temporary storage. Requires a tokio runtime.
pub async fn connect(endpoint: &Endpoint) -> io::Result<Stream> {
    let stream = UnixStream::connect(endpoint.as_path()).await?;
    let server = stream.peer_cred()?.uid();
    if server != euid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{endpoint} is served by another user (uid {server})"),
        ));
    }
    Ok(Stream(stream))
}

/// A blocking connect can hang on a full queue. Only Linux distinguishes a full queue
/// from an absent server here. Elsewhere check the primary lock.
pub fn probe(endpoint: &Endpoint) -> Probe {
    match connect_now(endpoint.as_path()) {
        Ok(()) => Probe::Answers,
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => Probe::Busy,
        Err(_) => Probe::Nobody,
    }
}

fn connect_now(path: &Path) -> io::Result<()> {
    // SAFETY: every field of `sockaddr_un` may be zero.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let name = path.as_os_str().as_bytes();
    if name.len() >= address.sun_path.len() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    for (to, from) in address.sun_path.iter_mut().zip(name) {
        *to = *from as libc::c_char;
    }
    // Tokio creates the socket nonblocking and close-on-exec.
    let socket = UnixSocket::new_stream()?;
    // SAFETY: the descriptor is open, and the address is a `sockaddr_un` of the length given.
    let connected = unsafe {
        libc::connect(
            socket.as_raw_fd(),
            (&raw const address).cast(),
            size_of::<libc::sockaddr_un>() as libc::socklen_t,
        )
    };
    if connected == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn remove_endpoint(endpoint: &Endpoint) -> io::Result<()> {
    match fs::remove_file(endpoint.as_path()) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

#[derive(Debug)]
pub struct LockFile {
    pub(crate) file: File,
}

impl Drop for LockFile {
    fn drop(&mut self) {
        // A concurrent fork can keep the open file description alive until exec.
        // Release the flock now, before closing our descriptor.
        let _ = self.file.unlock();
    }
}

/// Returns `None` if another process holds the lock.
pub fn try_lock(path: &Path) -> io::Result<Option<LockFile>> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(LockFile { file })),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

/// Reject symlinks and foreign owners. Clear group and world access on existing directories.
pub fn prepare_private_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    if !meta.is_dir() || meta.uid() != euid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is not a directory of this user", dir.display()),
        ));
    }
    if meta.mode() & 0o077 != 0 {
        fs::set_permissions(dir, Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub fn euid() -> u32 {
    // SAFETY: geteuid(2) has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

pub fn current_user() -> Option<UserId> {
    Some(UserId::Uid(euid()))
}

pub fn process_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 only checks that the process exists and may be signalled; nothing is sent.
    let sent = unsafe { libc::kill(pid, 0) } == 0;
    sent || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// The thin client distinguishes helpers by `argv[0]`.
pub fn link(target: &Path, link: &Path) -> io::Result<()> {
    match fs::symlink_metadata(link) {
        Ok(_) => fs::remove_file(link)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    std::os::unix::fs::symlink(target, link)
}

pub fn exec(program: &Path, args: &[OsString]) -> io::Error {
    Command::new(program).args(args).exec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_the_primary_lock_releases_it_even_with_an_inherited_descriptor() {
        let root = crate::test_tools::Scratch::new("ipc-lock").unwrap();
        let path = root.join(super::super::instance::LOCK_FILE);
        let primary = try_lock(&path).unwrap().unwrap();
        // A fork between open and drop holds the same open file description until exec.
        let inherited = primary.file.try_clone().unwrap();
        assert!(try_lock(&path).unwrap().is_none());
        drop(primary);
        assert!(try_lock(&path).unwrap().is_some());
        drop(inherited);
    }

    #[test]
    fn a_private_directory_is_created_with_mode_0700() {
        let dir = std::env::temp_dir().join(format!("ned-ipc-private-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        prepare_private_dir(&dir).unwrap();
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
        fs::set_permissions(&dir, Permissions::from_mode(0o755)).unwrap();
        prepare_private_dir(&dir).unwrap();
        assert_eq!(
            fs::metadata(&dir).unwrap().mode() & 0o777,
            0o700,
            "made private again"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_connection_carries_the_peers_credentials() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let dir = std::env::temp_dir().join(format!("ned-ipc-cred-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        prepare_private_dir(&dir).unwrap();
        let path = dir.join("default.sock");
        let endpoint = Endpoint::named(&path);
        assert_eq!(probe(&endpoint), Probe::Nobody, "nobody listens yet");
        let listener = Listener::bind(&endpoint).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert_eq!(probe(&endpoint), Probe::Answers);
        let mut client = connect(&endpoint).await.unwrap();
        client.0.write_all(b"x").await.unwrap();
        // Where the probe still has credentials, it arrives first with no data.
        let cred = loop {
            let (mut server, cred) = listener.accept().await.unwrap();
            let mut byte = [0];
            if server.0.read(&mut byte).await.unwrap() != 0 {
                assert_eq!(&byte, b"x");
                break cred;
            }
        };
        assert_eq!(cred.user, UserId::Uid(euid()));
        assert!(cred.is_current_user());
        assert_eq!(cred.pid, Some(std::process::id()));
        drop(listener);
        remove_endpoint(&endpoint).unwrap();
        assert!(!path.exists(), "the socket file is gone");
        remove_endpoint(&endpoint).expect("a missing socket is no error");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_socket_of_another_user_is_refused() {
        // Use a foreign socket we can connect to so the peer check itself must reject it.
        let served = ["/run/dbus/system_bus_socket", "/var/run/mDNSResponder"]
            .into_iter()
            .map(Path::new)
            .find(|path| {
                fs::metadata(path).is_ok_and(|meta| meta.uid() != euid())
                    && std::os::unix::net::UnixStream::connect(path).is_ok()
            });
        let Some(path) = served else { return };
        let err = connect(&Endpoint::named(path))
            .await
            .expect_err("not this user's");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
    }
}
