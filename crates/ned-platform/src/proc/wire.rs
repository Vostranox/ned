// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Wayland socket and shared memory for the virtual keyboard. Keep the interface available
//! on unsupported platforms so `ned-editor --vkbd` can report the error.

use std::io::{self, Read, Write};
use std::path::Path;
use std::time::Duration;

#[must_use]
pub const fn supported() -> bool {
    cfg!(all(unix, not(target_os = "macos")))
}

#[derive(Debug)]
pub struct WaylandSocket(imp::Socket);

#[derive(Debug)]
pub struct SharedMemory(imp::Memory);

impl WaylandSocket {
    pub fn connect(path: &Path) -> io::Result<WaylandSocket> {
        imp::connect(path).map(WaylandSocket)
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        imp::set_read_timeout(&self.0, timeout)
    }

    /// The compositor gets its own handle. A partial send counts as an error.
    pub fn send_with_memory(&self, message: &[u8], memory: &SharedMemory) -> io::Result<()> {
        imp::send_with_memory(&self.0, message, &memory.0)
    }
}

impl Read for WaylandSocket {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        imp::read(&mut self.0, buf)
    }
}

impl Write for WaylandSocket {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        imp::write(&mut self.0, buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        imp::flush(&mut self.0)
    }
}

impl SharedMemory {
    pub fn new(name: &str, bytes: &[u8]) -> io::Result<SharedMemory> {
        imp::memory(name, bytes).map(SharedMemory)
    }

    pub fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        imp::read_exact_at(&self.0, buf, offset)
    }
}

#[cfg(unix)]
mod imp {
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::os::fd::AsFd;
    use std::os::unix::fs::FileExt;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::time::Duration;

    use super::super::fds;

    pub type Socket = UnixStream;
    pub type Memory = File;

    pub fn connect(path: &Path) -> io::Result<Socket> {
        UnixStream::connect(path)
    }

    pub fn set_read_timeout(socket: &Socket, timeout: Option<Duration>) -> io::Result<()> {
        socket.set_read_timeout(timeout)
    }

    pub fn send_with_memory(socket: &Socket, message: &[u8], memory: &Memory) -> io::Result<()> {
        fds::send_with_fd(socket, message, memory.as_fd())
    }

    pub fn read(socket: &mut Socket, buf: &mut [u8]) -> io::Result<usize> {
        socket.read(buf)
    }

    pub fn write(socket: &mut Socket, buf: &[u8]) -> io::Result<usize> {
        socket.write(buf)
    }

    pub fn flush(socket: &mut Socket) -> io::Result<()> {
        socket.flush()
    }

    pub fn memory(name: &str, bytes: &[u8]) -> io::Result<Memory> {
        fds::memfd(name, bytes).map(File::from)
    }

    pub fn read_exact_at(memory: &Memory, buf: &mut [u8], offset: u64) -> io::Result<()> {
        memory.read_exact_at(buf, offset)
    }
}

#[cfg(not(unix))]
mod imp {
    use std::io;
    use std::path::Path;
    use std::time::Duration;

    #[derive(Debug)]
    pub enum Socket {}
    #[derive(Debug)]
    pub enum Memory {}

    fn unsupported() -> io::Error {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "the virtual keyboard is a Wayland client, and this system has no Wayland",
        )
    }

    pub fn connect(_: &Path) -> io::Result<Socket> {
        Err(unsupported())
    }

    pub fn set_read_timeout(socket: &Socket, _: Option<Duration>) -> io::Result<()> {
        match *socket {}
    }

    pub fn send_with_memory(socket: &Socket, _: &[u8], _: &Memory) -> io::Result<()> {
        match *socket {}
    }

    pub fn read(socket: &mut Socket, _: &mut [u8]) -> io::Result<usize> {
        match *socket {}
    }

    pub fn write(socket: &mut Socket, _: &[u8]) -> io::Result<usize> {
        match *socket {}
    }

    pub fn flush(socket: &mut Socket) -> io::Result<()> {
        match *socket {}
    }

    pub fn memory(_: &str, _: &[u8]) -> io::Result<Memory> {
        Err(unsupported())
    }

    pub fn read_exact_at(memory: &Memory, _: &mut [u8], _: u64) -> io::Result<()> {
        match *memory {}
    }
}
