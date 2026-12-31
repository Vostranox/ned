// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Outside NUL formats Git C-quotes special characters in paths.
//! With `core.quotePath` it also escapes bytes above 0x7f.

use std::borrow::Cow;
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ned_platform::fs::ssh::is_remote;
use ned_platform::remote::names::host_path_of_bytes;

/// Worktree-relative bytes with `/` separators. Untracked directories end in `/`.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RepoPath(Arc<[u8]>);

impl RepoPath {
    pub fn from_bytes(bytes: &[u8]) -> Self {
        Self(Arc::from(bytes))
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// The path as text. Invalid UTF-8 becomes U+FFFD, so two paths may read the same.
    pub fn to_str_lossy(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.0)
    }

    fn plain(&self) -> Option<&str> {
        std::str::from_utf8(&self.0).ok().filter(|name| {
            !name.starts_with('"') && name.trim() == *name && !name.chars().any(char::is_control)
        })
    }

    /// A one-line file heading. Quote names whose bytes would be lost or mistaken for a quoted path.
    pub fn heading(&self) -> Cow<'_, str> {
        match self.plain() {
            Some(name) => Cow::Borrowed(name),
            None => Cow::Owned(self.quoted()),
        }
    }

    /// A picker label also escapes commas, which separate multiple selections.
    pub fn label(&self) -> Cow<'_, str> {
        if self.as_bytes().contains(&b',') {
            Cow::Owned(self.quoted())
        } else {
            self.heading()
        }
    }

    /// A quoted path for a question. Escape literal backslashes too, so `\012` differs from a line feed.
    pub fn in_quotes(&self) -> String {
        match self.plain() {
            Some(name) if !name.contains(['\\', '"']) => format!("\"{name}\""),
            _ => self.quoted(),
        }
    }

    fn quoted(&self) -> String {
        use std::fmt::Write;
        let mut label = String::from("\"");
        for &byte in self.as_bytes() {
            match byte {
                b'"' | b'\\' => {
                    label.push('\\');
                    label.push(char::from(byte));
                }
                b' '..=b'~' if byte != b',' => label.push(char::from(byte)),
                _ => {
                    let _ = write!(label, "\\{byte:03o}");
                }
            }
        }
        label.push('"');
        label
    }

    /// Reads a picker label back from a menu argument. Free-form names may themselves start with quotes.
    pub fn from_label(label: &str) -> Self {
        if let Some((bytes, used)) = unquote(label.as_bytes())
            && used == label.len()
        {
            let path = Self::from_bytes(&bytes);
            if path.label() == label {
                return path;
            }
        }
        Self::from(label)
    }

    pub fn is_dir(&self) -> bool {
        self.0.last() == Some(&b'/')
    }

    pub fn to_os_string(&self) -> OsString {
        match gix::path::from_byte_slice(&self.0) {
            Ok(path) => path.as_os_str().to_owned(),
            // Only Windows refuses bytes, and git prints UTF-8 there.
            Err(_) => OsString::from(self.to_str_lossy().into_owned()),
        }
    }

    pub fn under(&self, root: &Path) -> PathBuf {
        root.join(self.relative_in(root))
    }

    /// On a remote host `notes\plan` can be a single name even when the client runs on Windows.
    pub fn relative_in(&self, root: &Path) -> PathBuf {
        if is_remote(root) {
            return host_path_of_bytes(&self.0);
        }
        PathBuf::from(self.to_os_string())
    }
}

impl fmt::Display for RepoPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_str_lossy())
    }
}

impl fmt::Debug for RepoPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.to_str_lossy())
    }
}

impl From<&str> for RepoPath {
    fn from(path: &str) -> Self {
        Self::from_bytes(path.as_bytes())
    }
}

/// Malformed quoted paths are taken verbatim.
pub fn decode(raw: &[u8]) -> Cow<'_, [u8]> {
    match unquote(raw) {
        Some((decoded, _)) => Cow::Owned(decoded),
        None => Cow::Borrowed(raw),
    }
}

/// Returns the decoded bytes and the number of input bytes consumed, including both quotes.
pub fn unquote(raw: &[u8]) -> Option<(Vec<u8>, usize)> {
    if raw.first() != Some(&b'"') {
        return None;
    }
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 1;
    while i < raw.len() {
        match raw[i] {
            b'"' => return Some((out, i + 1)),
            b'\\' => {
                let (byte, used) = escape(&raw[i + 1..])?;
                out.push(byte);
                i += 1 + used;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    None
}

fn escape(rest: &[u8]) -> Option<(u8, usize)> {
    let simple = match *rest.first()? {
        b'a' => 0x07,
        b'b' => 0x08,
        b't' => b'\t',
        b'n' => b'\n',
        b'v' => 0x0b,
        b'f' => 0x0c,
        b'r' => b'\r',
        b'"' => b'"',
        b'\\' => b'\\',
        b'0'..=b'3' => return octal(rest),
        _ => return None,
    };
    Some((simple, 1))
}

fn octal(rest: &[u8]) -> Option<(u8, usize)> {
    let digits = rest.get(..3)?;
    let mut value: u8 = 0;
    for &digit in digits {
        if !(b'0'..=b'7').contains(&digit) {
            return None;
        }
        value = value.checked_mul(8)?.checked_add(digit - b'0')?;
    }
    Some((value, 3))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picker_labels_preserve_bytes_and_literal_quotes() {
        for bytes in [
            b"\xff".as_slice(),
            b"comma, tab\t",
            b"\"quoted\"",
            b" spaced ",
            b"dir/file",
        ] {
            let path = RepoPath::from_bytes(bytes);
            let label = path.label();
            assert!(!label.contains([',', '\t']));
            assert_eq!(RepoPath::from_label(&label), path);
        }
        for name in ["\"file\"", "\"file\" suffix"] {
            assert_eq!(RepoPath::from_label(name), RepoPath::from(name));
        }
    }

    #[test]
    fn displayed_paths_are_one_line_each_and_all_different() {
        let shown = |bytes: &[u8]| RepoPath::from_bytes(bytes).heading().into_owned();
        for plain in ["dir/ä.txt", "a, b", "say \"hi\"", "back\\slash", "dir/"] {
            assert_eq!(shown(plain.as_bytes()), plain);
        }
        assert_eq!(shown(b"a\xfe"), r#""a\376""#);
        assert_eq!(shown(b"a\xff"), r#""a\377""#);
        assert_eq!(shown("a\u{fffd}".as_bytes()), "a\u{fffd}");
        assert_eq!(shown(b"two\nlines"), r#""two\012lines""#);
        assert_eq!(shown(b"end "), r#""end ""#);
        assert_eq!(shown(br#""a\376""#), r#""\"a\\376\"""#);
    }

    #[test]
    fn a_backslash_in_a_hosts_name_never_leads_to_another_file() {
        use ned_platform::fs::ssh::RemoteName;
        let root = Path::new("/ssh:h:/w");
        let listed = RepoPath::from("notes\\plan");
        for path in [listed.under(root), root.join(listed.relative_in(root))] {
            let name = RemoteName::parse(&path).expect("a remote name");
            assert_ne!(name.path(), Path::new("/w/notes/plan"));
            let operand = RemoteName::operand(&path);
            assert_eq!(operand.is_err(), ned_platform::RUNNING_ON_WINDOWS, "{operand:?}");
        }
    }
}
