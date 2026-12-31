// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Encode local paths byte by byte, including non-UTF-8 names. Decoding requires UTF-8.

use std::path::{Component, MAIN_SEPARATOR, Path, PathBuf, Prefix};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, percent_encode};

/// A path segment keeps RFC 3986's unreserved characters unencoded.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// Keep the Windows drive colon literal but encode colons in names like `/ssh:host:/p`.
const PREFIX: &AsciiSet = &SEGMENT.remove(b':');

const FILE: &str = "file://";

/// Windows also accepts rooted paths without a drive, including `/ssh:host:/p`.
pub fn from_path(path: &Path) -> Option<String> {
    if !path.has_root() {
        return None;
    }
    let mut uri = String::with_capacity(FILE.len() + path.as_os_str().len() + 8);
    uri.push_str(FILE);
    let mut separate = false;
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => match prefix.kind() {
                Prefix::UNC(host, share) | Prefix::VerbatimUNC(host, share) => {
                    // As an authority, localhost names a local path. Keep this host in the path.
                    if host.eq_ignore_ascii_case("localhost") {
                        uri.push_str("//");
                    }
                    push_segment(&mut uri, &mut separate, host.as_encoded_bytes());
                    push_segment(&mut uri, &mut separate, share.as_encoded_bytes());
                }
                _ => {
                    uri.push('/');
                    uri.extend(percent_encode(prefix.as_os_str().as_encoded_bytes(), PREFIX));
                }
            },
            Component::RootDir if !separate => uri.push('/'),
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => push_segment(&mut uri, &mut separate, b".."),
            Component::Normal(segment) => push_segment(&mut uri, &mut separate, segment.as_encoded_bytes()),
        }
    }
    Some(uri)
}

fn push_segment(uri: &mut String, separate: &mut bool, segment: &[u8]) {
    if *separate {
        uri.push('/');
    }
    uri.extend(percent_encode(segment, SEGMENT));
    *separate = true;
}

/// Ignore queries and fragments. Only Windows accepts remote hosts as UNC paths.
pub fn to_path(text: &str) -> Option<PathBuf> {
    let (host, path) = parts(text)?;
    let path = path.split(['?', '#']).next().unwrap_or(path);
    let decoded = percent_decode_str(path).decode_utf8().ok()?;
    if !host.is_empty() {
        if MAIN_SEPARATOR != '\\' || host.contains(['@', '#', '?']) {
            return None;
        }
        let host = percent_decode_str(host).decode_utf8().ok()?;
        let share = decoded.strip_prefix('/')?.split('/').next()?;
        // Neither name may introduce a separator, a drive or a device prefix.
        for name in [host.as_ref(), share] {
            if matches!(name, "" | "." | "..") || name.contains(['/', '\\', ':', '?', '\0']) {
                return None;
            }
        }
        return Some(PathBuf::from(format!("//{host}{decoded}")));
    }
    let local = match decoded.strip_prefix('/') {
        Some(rest) if MAIN_SEPARATOR == '\\' && crate::path::has_drive_prefix(rest.as_bytes()) => {
            if !rest[2..].starts_with(['/', '\\']) {
                return None;
            }
            rest
        }
        _ => &decoded,
    };
    Some(PathBuf::from(local))
}

/// The encoded path, query and fragment of a `file:` URI with an empty host or `localhost`.
/// Returns `None` for other hosts, even on Windows.
pub fn path_part(text: &str) -> Option<&str> {
    let (host, path) = parts(text)?;
    host.is_empty().then_some(path)
}

fn parts(text: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = text.split_once(':')?;
    if !scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    let Some(authority_and_path) = rest.strip_prefix("//") else {
        return rest.starts_with('/').then_some(("", rest));
    };
    let (host, path) = authority_and_path.split_at(authority_and_path.find('/')?);
    let host = if host.eq_ignore_ascii_case("localhost") {
        ""
    } else {
        host
    };
    Some((host, path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn a_share_has_a_host_and_a_path() {
        let uri = "file://server/team%20files/src/%23main.rs";
        let path = Path::new("//server/team files/src/#main.rs");
        for name in [
            path,
            Path::new(r"\\server\team files\src\#main.rs"),
            Path::new(r"\\?\UNC\server\team files\src\#main.rs"),
        ] {
            assert_eq!(from_path(name).as_deref(), Some(uri));
        }
        assert_eq!(to_path(&format!("{uri}?query#L2")).as_deref(), Some(path));
        for name in ["//server/share", "//localhost/share/x", "//wsl$/Debian/a b"] {
            let path = Path::new(name);
            assert_eq!(to_path(&from_path(path).unwrap()).as_deref(), Some(path));
        }
        for invalid in [
            "file://server/",
            "file://./share",
            "file://a%2Fb/share",
            "file://server/C:/x",
        ] {
            assert_eq!(to_path(invalid), None);
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_path_that_is_not_utf8_keeps_its_bytes() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;

        let latin1 = Path::new(OsStr::from_bytes(b"/tmp/caf\xe9"));
        assert_eq!(from_path(latin1).as_deref(), Some("file:///tmp/caf%E9"));
        assert_ne!(
            from_path(latin1),
            from_path(Path::new("/tmp/caf\u{FFFD}")),
            "not the URI of another file"
        );
    }
}
