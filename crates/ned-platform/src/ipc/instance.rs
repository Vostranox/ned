// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! The primary holds `default.lock`. Secondaries keep their PID-based endpoints even
//! after the primary exits. Each instance needs its own helper links so installations
//! can run different clients side by side. Keep blocking I/O off the core thread.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::{Endpoint, Listener, LockFile};

pub const PRIMARY: &str = "default";

/// Leave room for NUL in `sun_path` (108 bytes on Linux, 104 on macOS).
pub const MAX_SOCKET_PATH: usize = 100;

pub const LOCK_FILE: &str = "default.lock";

const BIN: &str = "bin";

const LONGEST_SOCKET: &str = "default-4294967295.sock";

pub fn instance_name(secondary: Option<u32>) -> String {
    match secondary {
        None => PRIMARY.to_owned(),
        Some(pid) => format!("{PRIMARY}-{pid}"),
    }
}

pub fn socket_file(name: &str) -> String {
    format!("{name}.sock")
}

pub fn socket_dir(runtime: &Path, app: &str) -> PathBuf {
    if runtime.join(LONGEST_SOCKET).as_os_str().len() <= MAX_SOCKET_PATH {
        runtime.to_path_buf()
    } else {
        temp_dir_of(app)
    }
}

/// Removing this directory at exit would race the next instance taking its lock.
pub fn temp_dir_of(app: &str) -> PathBuf {
    std::env::temp_dir().join(format!("{app}-{}", super::euid()))
}

/// Windows pipes share one namespace. Hash the directory to separate users and applications.
pub fn endpoint(dir: &Path, name: &str) -> Endpoint {
    let endpoint = binding(dir, name);
    #[cfg(windows)]
    if name == PRIMARY {
        return Endpoint {
            exact_primary: Some(xxhash_rust::xxh3::xxh3_64(dir.as_os_str().as_encoded_bytes())),
            ..endpoint
        };
    }
    endpoint
}

fn binding(dir: &Path, name: &str) -> Endpoint {
    #[cfg(windows)]
    let name = pipe_name(dir, name);
    #[cfg(not(windows))]
    let name = dir.join(socket_file(name));
    Endpoint::named(name)
}

#[cfg(any(windows, test))]
fn pipe_name(dir: &Path, name: &str) -> String {
    use crate::path::{Style, comparison_key_in, into_shown, lexical_in};

    // The lock in this directory is the same across case and separator changes.
    let key = match dir.to_str() {
        Some(text) => {
            let shown = lexical_in(text, Style::Windows);
            comparison_key_in(&shown, Style::Windows).into_bytes()
        }
        None => into_shown(dir.to_owned())
            .as_os_str()
            .as_encoded_bytes()
            .to_ascii_lowercase(),
    };
    pipe(xxhash_rust::xxh3::xxh3_64(&key), name)
}

#[cfg(any(windows, test))]
fn pipe(hash: u64, name: &str) -> String {
    format!(r"\\.\pipe\ned-{hash:016x}-{name}")
}

#[cfg(windows)]
impl Endpoint {
    /// On a miss, look for a primary started before the directory key was normalized.
    /// A busy pipe or an access error belongs to the requested endpoint.
    pub(super) fn try_pipe<T>(&self, mut open: impl FnMut(&OsStr) -> io::Result<T>) -> io::Result<T> {
        let result = open(self.as_os_str());
        if let Some(hash) = self.exact_primary
            && matches!(&result, Err(err) if err.kind() == io::ErrorKind::NotFound)
        {
            let exact = pipe(hash, PRIMARY);
            if self.as_os_str() != exact.as_str() {
                return open(OsStr::new(&exact));
            }
        }
        result
    }
}

/// Keep the claim alive while listening. Dropping it removes the Unix socket and releases any lock.
#[derive(Debug)]
pub struct Instance {
    dir: PathBuf,
    name: String,
    endpoint: Endpoint,
    lock: Option<LockFile>,
    bound: bool,
}

impl Instance {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub fn bin_dir(&self) -> PathBuf {
        self.dir.join(BIN).join(&self.name)
    }

    pub fn is_primary(&self) -> bool {
        self.lock.is_some()
    }

    /// Call inside a tokio runtime. The lock or secondary PID makes a stale socket safe to replace.
    pub fn listen(&mut self) -> io::Result<Listener> {
        super::remove_endpoint(&self.endpoint)?;
        let listener = Listener::bind(&self.endpoint)?;
        self.bound = true;
        Ok(listener)
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        if self.bound {
            // The next primary replaces its socket at bind. Startup cleanup handles dead secondaries.
            let _ = super::remove_endpoint(&self.endpoint);
        }
        // Keep primary links for long-lived clients such as tmux sessions.
        if !self.is_primary() {
            let _ = fs::remove_dir_all(self.bin_dir());
        }
    }
}

fn check_socket_path(dir: &Path, secondary: Option<u32>) -> io::Result<()> {
    let length = dir.join(socket_file(&instance_name(secondary))).as_os_str().len();
    if cfg!(unix) && length > MAX_SOCKET_PATH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("socket path is {length} bytes (maximum {MAX_SOCKET_PATH})"),
        ));
    }
    Ok(())
}

#[cfg(all(unix, test))]
#[test]
fn an_overlong_fallback_is_rejected_before_creating_it() {
    let long = "x".repeat(MAX_SOCKET_PATH);
    let dir = socket_dir(Path::new(&long), &long);
    for secondary in [None, Some(1234)] {
        let err = check_socket_path(&dir, secondary).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
    let fits = Path::new(&long[..MAX_SOCKET_PATH - socket_file(PRIMARY).len() - 1]);
    check_socket_path(fits, None).unwrap();
    assert!(check_socket_path(fits, Some(7)).is_err());
}

/// Takes the primary lock if available, otherwise claims a secondary. Rejects untrusted
/// owners and symlinks with `PermissionDenied`.
pub fn claim(dir: &Path, pid: u32) -> io::Result<Instance> {
    check_socket_path(dir, None)?;
    super::prepare_private_dir(dir)?;
    let lock = super::try_lock(&dir.join(LOCK_FILE))?;
    if lock.is_none() {
        check_socket_path(dir, Some(pid))?;
    }
    Ok(named(dir, pid, lock))
}

/// Leave the primary slot available even when the lock is free (`-Q`, `--safe`).
pub fn claim_secondary(dir: &Path, pid: u32) -> io::Result<Instance> {
    check_socket_path(dir, Some(pid))?;
    super::prepare_private_dir(dir)?;
    Ok(named(dir, pid, None))
}

fn named(dir: &Path, pid: u32, lock: Option<LockFile>) -> Instance {
    let name = instance_name(lock.is_none().then_some(pid));
    clean_stale(dir, pid);
    Instance {
        dir: dir.to_path_buf(),
        endpoint: binding(dir, &name),
        name,
        lock,
        bound: false,
    }
}

pub fn clean_stale(dir: &Path, own: u32) {
    // The next instance retries any cleanup that fails.
    for socket in left_behind(dir, ".sock", own) {
        let _ = fs::remove_file(socket);
    }
    for links in left_behind(&dir.join(BIN), "", own) {
        let _ = fs::remove_dir_all(links);
    }
}

fn left_behind(dir: &Path, suffix: &str, own: u32) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            secondary_pid(&entry.file_name(), suffix)
                .is_some_and(|pid| pid != own && !super::process_alive(pid))
        })
        .map(|entry| entry.path())
        .collect()
}

fn secondary_pid(name: &OsStr, suffix: &str) -> Option<u32> {
    let name = name.to_str()?;
    name.strip_prefix(PRIMARY)?
        .strip_prefix('-')?
        .strip_suffix(suffix)?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_endpoint_is_a_socket_on_unix_and_a_pipe_per_directory_on_windows() {
        let dir = Path::new("/run/user/1000/ned");
        let expected = if cfg!(windows) {
            pipe_name(dir, "default-42").into()
        } else {
            dir.join("default-42.sock").into_os_string()
        };
        assert_eq!(endpoint(dir, "default-42").as_os_str(), expected);
        let pipe = pipe_name(dir, "default");
        assert!(pipe.starts_with(r"\\.\pipe\ned-"), "{pipe}");
        assert!(pipe.ends_with("-default"), "{pipe}");
        assert_eq!(pipe.len(), r"\\.\pipe\ned-".len() + 16 + "-default".len());
        assert_eq!(pipe, pipe_name(dir, "default"), "stable");
        assert_ne!(pipe, pipe_name(Path::new("/run/user/1001/ned"), "default"));
    }

    #[test]
    fn different_spellings_of_the_windows_runtime_directory_reach_one_pipe() {
        let pipe = |dir: &str| pipe_name(Path::new(dir), PRIMARY);
        assert_eq!(pipe(r"C:\Temp\notes-0"), pipe("c:/temp/NOTES-0"));
        assert_eq!(pipe(r"\\?\C:\Temp\notes-0"), pipe("C:/TEMP//./notes-0/"));
        assert_eq!(pipe(r"\\?\UNC\BOX\Share\Notes"), pipe("//box/share/notes/"));
        assert_ne!(pipe("C:/Temp/notes-0"), pipe("C:/Temp/other-0"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_running_primary_keeps_its_pipe_until_it_stops() {
        use crate::ipc::{answers, connect};

        let dir = PathBuf::from(format!(r"C:\Temp\Notes-{}", std::process::id()));
        let hash = xxhash_rust::xxh3::xxh3_64(dir.as_os_str().as_encoded_bytes());
        let old = Endpoint::named(pipe(hash, PRIMARY));
        let _listener = Listener::bind(&old).unwrap();
        let primary = endpoint(&dir, PRIMARY);
        assert_ne!(old, primary);
        assert!(!answers(&Endpoint::named(primary.as_os_str())));
        assert!(answers(&primary));
        connect(&primary).await.unwrap();
    }

    #[test]
    fn the_links_of_an_instance_that_died_go_at_the_next_start() {
        let root = crate::test_tools::Scratch::new("ipc-links").expect("a scratch directory");
        let first = claim(&root, 1).unwrap();
        let dead = root.join(BIN).join(instance_name(Some(u32::MAX - 3)));
        for links in [&dead, &first.bin_dir()] {
            fs::create_dir_all(links).unwrap();
            fs::write(links.join("ned"), "").unwrap();
        }
        let second = claim_secondary(&root, 2).unwrap();
        assert!(!dead.exists());
        assert!(
            first.bin_dir().join("ned").exists(),
            "the running one keeps its own"
        );
        let links = second.bin_dir();
        fs::create_dir_all(&links).unwrap();
        drop((first, second));
        assert!(!links.exists(), "a secondary's go with it");
    }
}
