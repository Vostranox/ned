// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Host paths and remote names. A compiler's message, a language server's URI or an OSC 7 report
//! uses the host's path (`/home/u/p/x.rs`). ned uses a remote name (`/ssh:u@h:/home/u/p/x.rs`).

#[cfg(any(not(unix), test))]
use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crate::file_uri;
use crate::fs::ssh::{ConnectionKey, RemoteName, is_remote};
use crate::path::{Style, has_drive_prefix, is_wsl_server, lexical_in};
use crate::remote::wsl::WSL;

/// Append a relative name from a Unix host. On Windows a name like
/// `x:notes` would otherwise replace the directory with a drive.
pub fn push_host_name(dir: &mut PathBuf, name: &OsStr) {
    if Style::HOST == Style::Windows {
        dir.push("");
        dir.as_mut_os_string().push(name);
    } else {
        dir.push(name);
    }
}

pub fn join_reported(dir: &Path, name: &Path) -> PathBuf {
    if Style::HOST == Style::Windows
        && has_drive_prefix(name.as_os_str().as_encoded_bytes())
        && (is_remote(dir) || crate::path::is_wsl_share_in(&dir.to_string_lossy()))
    {
        let mut target = dir.to_path_buf();
        push_host_name(&mut target, name.as_os_str());
        target
    } else {
        dir.join(name)
    }
}

pub fn remote_name(prefix: &str, path: &Path) -> PathBuf {
    let share = crate::remote::wsl::share_name(&path.to_string_lossy()).is_some();
    if !crate::path::is_posix_absolute(path) || is_remote(path) || share {
        return path.to_path_buf();
    }
    let mut name = OsString::with_capacity(prefix.len() + path.as_os_str().len());
    name.push(prefix);
    name.push(path.as_os_str());
    PathBuf::from(name)
}

/// A different OSC 7 host can indicate a nested SSH session.
pub fn reported_dir(prefix: &str, uri: &str, node: Option<&str>) -> Option<PathBuf> {
    // Shell integration reports a raw path in kitty's form. Percent signs there are literal.
    let (host, path) = if let Some(rest) = uri.strip_prefix("kitty-shell-cwd://") {
        let slash = rest.find('/')?;
        (rest[..slash].to_owned(), PathBuf::from(&rest[slash..]))
    } else {
        split_file_uri(uri)?
    };
    if !crate::path::is_posix_absolute(&path)
        || !(host.is_empty()
            || host.eq_ignore_ascii_case("localhost")
            || node.is_none_or(|node| same_host(&host, node)))
    {
        return None;
    }
    Some(remote_name(prefix, &path))
}

#[derive(Debug, PartialEq, Eq)]
enum Machine {
    Here,
    Remote(ConnectionKey),
    Server(String),
    /// A Windows device path can lead to another machine even without a server name.
    Unknown,
}

/// Even inspecting a path from a document can contact another host. Check both spellings
/// because normalization can expose a remote name (`/./ssh:host:/p`). User-mapped drives
/// and local WSL shares count as local.
pub fn stays_on_host(path: &Path, dir: &Path) -> bool {
    stays_on_host_in(path, dir, Style::HOST)
}

pub(super) fn stays_on_host_in(path: &Path, dir: &Path, style: Style) -> bool {
    let stays = |path: &Path| match Machine::of(path, style) {
        Machine::Here => true,
        Machine::Unknown => false,
        other => other == Machine::of(dir, style),
    };
    stays(path) && stays(Path::new(&lexical_in(&path.to_string_lossy(), style)))
}

impl Machine {
    fn of(path: &Path, style: Style) -> Machine {
        let remote = |path: &Path| {
            let name = RemoteName::parse(path)?;
            let here = matches!(name.hops(), [hop] if hop.method() == WSL);
            Some(if here {
                Machine::Here
            } else {
                Machine::Remote(name.key())
            })
        };
        if style == Style::Unix {
            return remote(path).unwrap_or(Machine::Here);
        }
        let text = path.to_string_lossy();
        // ned reads `\ssh:host:\p` as `/ssh:host:/p`, and Windows takes either separator.
        let text = text.replace('\\', "/");
        if let Some(machine) = remote(Path::new(&text)) {
            return machine;
        }
        let device = ["//?/", "//./", "/??/"]
            .iter()
            .find_map(|lead| text.strip_prefix(lead));
        let share = match device {
            // `..` can climb from a drive to another device.
            Some(rest) if rest.split('/').any(|part| part == "..") => return Machine::Unknown,
            Some(rest) if has_drive_prefix(rest.as_bytes()) => return Machine::Here,
            Some(rest) => match rest.split_once('/') {
                Some((unc, share)) if unc.eq_ignore_ascii_case("UNC") => share,
                _ => return Machine::Unknown,
            },
            None => match text.strip_prefix("//") {
                Some(share) => share,
                None => return Machine::Here,
            },
        };
        let mut parts = share.split('/');
        match (parts.next().unwrap_or_default(), parts.next()) {
            ("" | "." | "..", _) | (_, Some("." | "..")) => Machine::Unknown,
            (server, _) if is_wsl_server(server) => Machine::Here,
            (server, _) => Machine::Server(server.to_lowercase()),
        }
    }
}

fn same_host(a: &str, b: &str) -> bool {
    let short = |name: &str| name.split('.').next().unwrap_or_default().to_ascii_lowercase();
    a.eq_ignore_ascii_case(b) || ((!a.contains('.') || !b.contains('.')) && short(a) == short(b))
}

#[cfg(unix)]
pub fn host_path_of_bytes(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}

#[cfg(not(unix))]
pub fn host_path_of_bytes(bytes: &[u8]) -> PathBuf {
    PathBuf::from(printed_name_in(&String::from_utf8_lossy(bytes), Style::HOST).into_owned())
}

/// Use WSL's encoding for a literal backslash so Windows won't split a Unix file name.
const BACKSLASH_IN_NAME: char = '\u{f05c}';

#[cfg(any(not(unix), test))]
fn printed_name_in(text: &str, style: Style) -> Cow<'_, str> {
    if style == Style::Windows && text.contains('\\') {
        Cow::Owned(text.replace('\\', BACKSLASH_IN_NAME.encode_utf8(&mut [0; 4])))
    } else {
        Cow::Borrowed(text)
    }
}

pub(crate) fn is_unnameable_in(path: &Path, style: Style) -> bool {
    style == Style::Windows && path.to_string_lossy().contains(BACKSLASH_IN_NAME)
}

pub fn split_file_uri(uri: &str) -> Option<(String, PathBuf)> {
    let (scheme, rest) = uri.split_once(':')?;
    if !scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    let Some(authority_and_path) = rest.strip_prefix("//") else {
        return Some((String::new(), file_uri::to_path(uri)?));
    };
    let slash = authority_and_path.find('/')?;
    let host = &authority_and_path[..slash];
    let local = format!("file://{}", &authority_and_path[slash..]);
    let host = if host.eq_ignore_ascii_case("localhost") {
        ""
    } else {
        host
    };
    Some((host.to_owned(), file_uri::to_path(&local)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_backslash_in_a_hosts_name_never_becomes_a_separator() {
        let name = "notes\\plan";
        assert_eq!(printed_name_in(name, Style::Unix), name);
        let printed = printed_name_in(name, Style::Windows);
        assert!(!printed.contains(['\\', '/']), "{printed}");
        let path = Path::new("/home/me").join(&*printed);
        assert!(is_unnameable_in(&path, Style::Windows));
        assert!(!is_unnameable_in(&path, Style::Unix));
        assert!(!is_unnameable_in(
            Path::new("/home/me/notes/plan"),
            Style::Windows
        ));
        assert_eq!(printed_name_in("notes/plan", Style::Windows), "notes/plan");
    }

    #[test]
    fn a_listed_name_never_leads_to_another_file() {
        let listed = Path::new("/ssh:host:/home/me").join(host_path_of_bytes(b"notes\\plan"));
        let name = crate::fs::ssh::RemoteName::parse(&listed).expect("a remote name");
        assert_ne!(name.path(), Path::new("/home/me/notes/plan"));
        let operand = crate::fs::ssh::RemoteName::operand(&listed);
        assert_eq!(operand.is_err(), crate::RUNNING_ON_WINDOWS, "{operand:?}");
        let real = Path::new("/ssh:host:/home/me").join(host_path_of_bytes(b"notes/plan"));
        let name = crate::fs::ssh::RemoteName::parse(&real).expect("a remote name");
        assert_eq!(name.path(), Path::new("/home/me/notes/plan"));
    }
}
