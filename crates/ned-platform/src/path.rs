// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026-2027 Vostranox

//! Display and match paths with `/` on every platform. On Unix `\` is part of a name.
//! Verbatim Windows paths without a drive or share spelling stay native.

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};

pub const NULL_DEVICE: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

/// Budget a generated filename in UTF-16 units on Windows and macOS and
/// bytes elsewhere. The filesystem still decides whether the name fits.
pub fn name_units(c: char) -> usize {
    if cfg!(any(windows, target_os = "macos")) {
        c.len_utf16()
    } else {
        c.len_utf8()
    }
}

/// Keep undecodable parts distinct during text operations such as regexp
/// capture and replacement. Each occupies one otherwise unused character.
pub fn edit_name(name: &OsStr, edit: impl FnOnce(&str) -> Option<String>) -> Option<OsString> {
    if let Some(text) = name.to_str() {
        return edit(text).map(OsString::from);
    }
    let shown = name.to_string_lossy();
    let mut unused = ('\u{f0000}'..='\u{ffffd}').filter(|&c| !shown.contains(c));
    let mut original = std::collections::BTreeMap::new();
    let mut encode = |part| {
        let c = unused.next()?;
        original.insert(c, part);
        Some(c)
    };
    let mut text = String::new();
    #[cfg(unix)]
    for chunk in name.as_encoded_bytes().utf8_chunks() {
        use std::os::unix::ffi::OsStrExt;
        text.push_str(chunk.valid());
        if !chunk.invalid().is_empty() {
            text.push(encode(OsStr::from_bytes(chunk.invalid()).to_owned())?);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        for ch in char::decode_utf16(name.encode_wide()) {
            text.push(match ch {
                Ok(c) => c,
                Err(e) => encode(OsString::from_wide(&[e.unpaired_surrogate()]))?,
            });
        }
    }
    let mut out = OsString::new();
    for ch in edit(&text)?.chars() {
        match original.get(&ch) {
            Some(raw) => out.push(raw),
            None => out.push(ch.encode_utf8(&mut [0; 4])),
        }
    }
    Some(out)
}

/// A Cargo installation can outlive its checkout. Archives carry no path to the builder's tree.
#[must_use]
pub fn checkout_root() -> Option<&'static Path> {
    #[cfg(feature = "dist")]
    {
        None
    }
    #[cfg(not(feature = "dist"))]
    {
        static ROOT: std::sync::OnceLock<Option<&Path>> = std::sync::OnceLock::new();
        *ROOT.get_or_init(|| {
            let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
            let root = manifest.parent()?.parent()?;
            manifest.is_dir().then_some(root)
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Unix,
    Windows,
}

impl Style {
    pub const HOST: Style = if cfg!(windows) {
        Style::Windows
    } else {
        Style::Unix
    };

    #[must_use]
    pub const fn is_separator(self, c: char) -> bool {
        match self {
            Style::Unix => c == '/',
            Style::Windows => c == '/' || c == '\\',
        }
    }

    #[must_use]
    pub fn ends_with_separator(self, path: &Path) -> bool {
        path.as_os_str()
            .as_encoded_bytes()
            .last()
            .is_some_and(|&b| self.is_separator(char::from(b)))
    }

    #[must_use]
    pub fn with_trailing_separator(self, mut shown: String) -> String {
        if !self.ends_with_separator(Path::new(&shown)) {
            let native = self == Style::Windows && shown.starts_with(r"\\?\");
            shown.push(if native { '\\' } else { '/' });
        }
        shown
    }

    #[must_use]
    pub const fn search_path_args(self) -> &'static [&'static str] {
        match self {
            Style::Windows => &["--path-separator=/"],
            Style::Unix => &[],
        }
    }
}

#[must_use]
pub fn listing_char(c: char) -> char {
    if c.is_control() { '?' } else { c }
}

#[must_use]
pub fn shown(path: &Path) -> Cow<'_, str> {
    match path.to_string_lossy() {
        Cow::Borrowed(text) => shown_in(text, Style::HOST),
        Cow::Owned(text) => Cow::Owned(shown_in(&text, Style::HOST).into_owned()),
    }
}

#[must_use]
pub fn shown_in(text: &str, style: Style) -> Cow<'_, str> {
    if style == Style::Unix {
        return Cow::Borrowed(text);
    }
    let (lead, rest) = if let Some(rest) = text
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| text.strip_prefix("//?/UNC/"))
    {
        ("//", rest)
    } else if let Some(rest) = text.strip_prefix(r"\\?\").or_else(|| text.strip_prefix("//?/")) {
        // A volume name without its namespace would be relative to the current directory.
        if !has_drive_prefix(rest.as_bytes()) {
            return native_in(text, style);
        }
        ("", rest)
    } else {
        ("", text)
    };
    if lead.is_empty() && !rest.contains('\\') {
        return Cow::Borrowed(rest);
    }
    Cow::Owned(format!("{lead}{}", rest.replace('\\', "/")))
}

/// A shown path without trailing separators, keeping the slash of a root such as `/` or `C:/`.
#[must_use]
pub fn shown_trimmed_in(text: &str, style: Style) -> String {
    let mut path = shown_in(text, style).into_owned();
    let end = path
        .trim_end_matches(|c| style.is_separator(c))
        .len()
        .max(root_len_in(&path, style));
    path.truncate(end);
    path
}

#[must_use]
pub fn shown_dir(path: &Path) -> String {
    Style::HOST.with_trailing_separator(shown(path).into_owned())
}

#[must_use]
pub fn typed(text: &str) -> PathBuf {
    PathBuf::from(shown_in(text, Style::HOST).into_owned())
}

#[cfg(feature = "sys")]
#[must_use]
pub fn expand_tilde(name: &Path) -> Cow<'_, Path> {
    if name.starts_with("~") {
        expand_tilde_in(name, crate::dirs::home().as_deref(), Style::HOST)
    } else {
        shown_path_in(name, Style::HOST)
    }
}

/// A trailing slash still identifies a directory after expansion.
#[must_use]
pub fn expand_tilde_in<'a>(name: &'a Path, home: Option<&Path>, style: Style) -> Cow<'a, Path> {
    let name = shown_path_in(name, style);
    let Some((rest, home)) = name.strip_prefix("~").ok().zip(home) else {
        return name;
    };
    let mut path = shown_path_in(home, style).into_owned().into_os_string();
    let directory = name.as_os_str().as_encoded_bytes().ends_with(b"/");
    if !rest.as_os_str().is_empty() {
        if !path.is_empty() && !path.as_encoded_bytes().ends_with(b"/") {
            path.push("/");
        }
        path.push(rest);
    }
    if directory && !path.as_encoded_bytes().ends_with(b"/") {
        path.push("/");
    }
    Cow::Owned(PathBuf::from(path))
}

fn shown_path_in(path: &Path, style: Style) -> Cow<'_, Path> {
    let bytes = path.as_os_str().as_encoded_bytes();
    if style == Style::Unix || (!bytes.contains(&b'\\') && !bytes.starts_with(b"//?/")) {
        return Cow::Borrowed(path);
    }
    Cow::Owned(match path.to_str() {
        Some(text) => PathBuf::from(shown_in(text, style).into_owned()),
        None => into_shown(path.to_owned()),
    })
}

/// Normalize the canonical path to [`shown`] form so it compares with stored paths.
pub fn canonical(path: &Path) -> io::Result<PathBuf> {
    let real = std::fs::canonicalize(path);
    #[cfg(windows)]
    let real = real.map_err(canonical_error);
    Ok(into_shown(real?))
}

/// Some RAM disks and virtual drives cannot report a final path name.
#[cfg(windows)]
fn canonical_error(err: io::Error) -> io::Error {
    use windows_sys::Win32::Foundation::{ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED};
    match err.raw_os_error().map(i32::cast_unsigned) {
        Some(ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED) => io::Error::new(io::ErrorKind::Unsupported, err),
        _ => err,
    }
}

/// macOS can report the launch symlink. Resolve it to find the accompanying executable.
#[must_use]
pub fn current_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let linked = std::fs::symlink_metadata(&exe).is_ok_and(|meta| meta.file_type().is_symlink());
    if linked {
        return Some(canonical(&exe).unwrap_or(exe));
    }
    Some(exe)
}

/// Preserve non-Unicode names here. [`shown`] would replace lone surrogates with U+FFFD.
#[must_use]
pub fn into_shown(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let bytes = path.as_os_str().as_encoded_bytes();
        if !bytes.contains(&b'\\') && !bytes.starts_with(b"//?/") {
            return path;
        }
        let units: Vec<u16> = path.as_os_str().encode_wide().collect();
        PathBuf::from(std::ffi::OsString::from_wide(&shown_wide(&units)))
    }
    #[cfg(not(windows))]
    path
}

const BACKSLASH: u16 = 0x5C;
const SLASH: u16 = 0x2F;

/// [`shown_in`] for Windows paths, preserving even unpaired UTF-16 surrogates.
#[must_use]
pub fn shown_wide(units: &[u16]) -> Vec<u16> {
    // `\\?\UNC\` and `\\?\`.
    const UNC: [u16; 8] = [0x5C, 0x5C, 0x3F, 0x5C, 0x55, 0x4E, 0x43, 0x5C];
    const UNC_SLASH: [u16; 8] = [SLASH, SLASH, 0x3F, SLASH, 0x55, 0x4E, 0x43, SLASH];
    let (lead, rest): (&[u16], &[u16]) = if let Some(rest) = units
        .strip_prefix(&UNC[..])
        .or_else(|| units.strip_prefix(&UNC_SLASH[..]))
    {
        (&[SLASH, SLASH], rest)
    } else if let Some(rest) = units
        .strip_prefix(&UNC[..4])
        .or_else(|| units.strip_prefix(&UNC_SLASH[..4]))
    {
        // Only an ASCII drive letter and colon can lose the prefix here.
        if !matches!(rest, [0x41..=0x5A | 0x61..=0x7A, 0x3A, ..]) {
            return native_wide(units.iter().copied());
        }
        (&[], rest)
    } else {
        (&[], units)
    };
    lead.iter()
        .copied()
        .chain(rest.iter().map(|&u| if u == BACKSLASH { SLASH } else { u }))
        .collect()
}

fn native_wide(units: impl Iterator<Item = u16>) -> Vec<u16> {
    units.map(|u| if u == SLASH { BACKSLASH } else { u }).collect()
}

#[must_use]
pub fn native(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let units = native_wide(path.as_os_str().encode_wide());
        PathBuf::from(std::ffi::OsString::from_wide(&units))
    }
    #[cfg(not(windows))]
    path.to_path_buf()
}

#[must_use]
pub fn native_in(text: &str, style: Style) -> Cow<'_, str> {
    match style {
        Style::Windows if text.contains('/') => Cow::Owned(text.replace('/', "\\")),
        _ => Cow::Borrowed(text),
    }
}

pub(crate) fn has_drive_prefix(bytes: &[u8]) -> bool {
    matches!(bytes, [letter, b':', ..] if letter.is_ascii_alphabetic())
}

#[must_use]
pub fn is_drive_relative(path: &Path) -> bool {
    crate::RUNNING_ON_WINDOWS && has_drive_prefix(path.as_os_str().as_encoded_bytes()) && !path.has_root()
}

/// Joins a file argument to the launch directory. On Windows `C:name` uses that directory
/// on its own drive, and the caller's current directory for C otherwise.
#[cfg(feature = "sys")]
#[must_use]
pub fn join_argument(dir: &Path, path: &Path) -> PathBuf {
    #[cfg(windows)]
    if is_drive_relative(path) {
        return join_drive_relative(dir, path, crate::dirs::system_drive_dir());
    }
    dir.join(path)
}

#[cfg(all(windows, feature = "sys"))]
fn join_drive_relative(dir: &Path, path: &Path, system: Option<&Path>) -> PathBuf {
    use std::path::{Component, Prefix};

    let mut parts = path.components();
    if let Some(Component::Prefix(prefix)) = parts.next()
        && let Prefix::Disk(drive) = prefix.kind()
    {
        for base in std::iter::once(dir).chain(system) {
            if let Some(Component::Prefix(prefix)) = base.components().next()
                && matches!(prefix.kind(), Prefix::Disk(d) | Prefix::VerbatimDisk(d) if d.eq_ignore_ascii_case(&drive))
            {
                return if base.is_absolute() {
                    base.join(parts.as_path())
                } else {
                    path.to_owned()
                };
            }
        }
        // Resolve only the drive so the caller can keep parent components across links.
        if let Ok(base) = std::path::absolute(prefix.as_os_str()) {
            return base.join(parts.as_path());
        }
    }
    path.to_owned()
}

/// Use [`shown`] separators first so keys agree with [`below_in`].
#[must_use]
pub fn comparison_key_in(shown: &str, style: Style) -> String {
    match style {
        Style::Unix => shown.to_owned(),
        Style::Windows => shown.to_ascii_lowercase(),
    }
}

/// Includes the drive or share prefix, even for a drive-relative path such as `C:x`.
#[must_use]
pub fn root_len_in(text: &str, style: Style) -> usize {
    let sep = |c: char| style.is_separator(c);
    match style {
        Style::Unix => usize::from(text.starts_with('/')),
        Style::Windows => {
            let bytes = text.as_bytes();
            if has_drive_prefix(bytes) {
                return if text[2..].starts_with(sep) { 3 } else { 2 };
            }
            let mut chars = text.chars();
            let (first, second) = (chars.next(), chars.next());
            if first.is_some_and(sep) && second.is_some_and(sep) {
                // `//server/share/`: the server and the share are the prefix.
                let mut end = 2;
                for _ in 0..2 {
                    let part = text[end..].find(sep).map_or(text.len(), |at| end + at);
                    end = (part + 1).min(text.len());
                }
                return end;
            }
            usize::from(first.is_some_and(sep))
        }
    }
}

/// On Windows `/x` needs a current drive and `C:x` needs a current directory.
#[must_use]
pub fn is_absolute_in(text: &str, style: Style) -> bool {
    match style {
        Style::Unix => text.starts_with('/'),
        Style::Windows => {
            let bytes = text.as_bytes();
            let drive =
                has_drive_prefix(bytes) && bytes.get(2).is_some_and(|&b| style.is_separator(char::from(b)));
            let share = text.starts_with(['/', '\\']) && root_len_in(text, style) > 2;
            drive || share
        }
    }
}

/// `path` without `.` and `..` (nothing is resolved on disk), in the [`shown`] form; a `..` never climbs
/// above the root or a drive's or share's prefix, and one of a relative path with nothing before it stays.
#[must_use]
pub fn lexical(path: &Path) -> PathBuf {
    PathBuf::from(lexical_in(&shown(path), Style::HOST))
}

/// POSIX hosts use `/` as their root even when the editor runs on Windows.
#[must_use]
pub fn is_posix_absolute(path: &Path) -> bool {
    path.as_os_str().as_encoded_bytes().starts_with(b"/")
}

#[must_use]
pub fn lexical_in(text: &str, style: Style) -> String {
    let text = shown_in(text, style);
    let root = root_len_in(&text, style);
    let (prefix, rest) = text.split_at(root);
    let mut parts: Vec<&str> = Vec::new();
    for part in rest.split(|c| style.is_separator(c)) {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|p| *p != "..") => {
                parts.pop();
            }
            ".." if root > 0 => {}
            other => parts.push(other),
        }
    }
    let mut out = prefix.replace('\\', "/");
    if style == Style::Windows && root > 3 && !out.ends_with('/') && !parts.is_empty() {
        out.push('/');
    }
    out.push_str(&parts.join("/"));
    if out.is_empty() {
        out.push('.');
    }
    out
}

/// The suffix includes its leading `/` and is empty for `dir` itself. Windows ignores ASCII case.
#[must_use]
pub fn below_in<'a>(path: &'a str, dir: &str, style: Style) -> Option<&'a str> {
    let dir = dir.strip_suffix('/').unwrap_or(dir);
    if dir.is_empty() || path.len() < dir.len() || !path.is_char_boundary(dir.len()) {
        return None;
    }
    let (head, rest) = path.split_at(dir.len());
    let same = match style {
        Style::Unix => head == dir,
        Style::Windows => head.eq_ignore_ascii_case(dir),
    };
    (same && (rest.is_empty() || rest.starts_with('/'))).then_some(rest)
}

#[must_use]
pub fn below(path: &Path, dir: &Path) -> Option<PathBuf> {
    if let Ok(rest) = path.strip_prefix(dir) {
        return Some(rest.to_path_buf());
    }
    if Style::HOST == Style::Unix {
        return None;
    }
    // A remote name (`/wsl:d:/…`, `/ssh:h:/…`) and WSL's share name Linux file systems, where case counts.
    #[cfg(feature = "sys")]
    let remote = crate::fs::ssh::is_remote(dir);
    #[cfg(not(feature = "sys"))]
    let remote = false;
    let (path, dir) = (shown(path), shown(dir));
    let style = if remote || is_wsl_share_in(&dir) {
        Style::Unix
    } else {
        Style::HOST
    };
    below_in(&path, &dir, style).map(|rest| PathBuf::from(rest.trim_start_matches('/')))
}

/// Adopt only case and separator changes from `real`. Preserve junctions, mapped drives
/// and the original case on WSL shares.
#[must_use]
pub fn on_disk(path: &Path, real: &Path) -> PathBuf {
    if Style::HOST == Style::Unix {
        return path.to_path_buf();
    }
    let (shown_path, shown_real) = (shown(path), shown(real));
    let path_text = shown_path.strip_suffix('/').unwrap_or(&shown_path);
    let same = !is_wsl_share_in(path_text)
        && below_in(&shown_real, path_text, Style::Windows)
            .is_some_and(|rest| rest.is_empty() || rest == "/");
    if same {
        real.to_path_buf()
    } else {
        path.to_path_buf()
    }
}

#[must_use]
pub fn relative(root: &Path, path: &Path) -> String {
    below(path, root).map_or_else(|| shown(path).into_owned(), |rest| shown(&rest).into_owned())
}

/// Abbreviate only an absolute home other than the root.
#[must_use]
pub fn abbreviated_in(path: &str, home: Option<&str>, style: Style) -> String {
    let path = shown_in(path, style);
    let home = home.map(|h| shown_in(h, style));
    let home = home
        .as_deref()
        .filter(|h| is_absolute_in(h, style))
        .map(|h| h.trim_end_matches('/'))
        .filter(|h| h.len() > root_len_in(h, style));
    match home.and_then(|h| below_in(&path, h, style)) {
        Some(rest) => format!("~{rest}"),
        None => path.into_owned(),
    }
}

/// Byte offset where the typed path starts over. `//` restarts at the second slash and a
/// `~` component at the tilde. Windows also allows a new drive after a separator.
#[must_use]
pub fn restart_in(text: &str, style: Style) -> usize {
    let bytes = text.as_bytes();
    let sep = |b: u8| style.is_separator(char::from(b));
    let mut start = 0;
    for i in 0..bytes.len() {
        if !sep(bytes[i]) {
            continue;
        }
        let next = bytes.get(i + 1).copied();
        // A share keeps both leading separators, including after a directory's final separator.
        if next.is_some_and(sep) {
            start = if style == Style::Windows && (i == 0 || sep(bytes[i - 1])) {
                i
            } else {
                i + 1
            };
            continue;
        }
        let home = next == Some(b'~') && bytes.get(i + 2).is_none_or(|&b| sep(b));
        let drive = style == Style::Windows
            && has_drive_prefix(&bytes[i + 1..])
            && bytes.get(i + 3).is_none_or(|&b| sep(b))
            && &text[start..=i] != r"\\?\";
        if home || drive {
            start = i + 1;
        }
    }
    start
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptRoot<'a> {
    /// A drive letter and colon. Completion adds the slash before listing the drive.
    Drive(&'a str),
    /// A UNC server followed by a separator, still waiting for the share name.
    Server,
    /// A complete UNC share without a trailing separator. Its entries need a separator on insertion.
    Share,
}

#[must_use]
pub fn prompt_root_in(text: &str, style: Style) -> Option<PromptRoot<'_>> {
    if style == Style::Unix {
        return None;
    }
    let sep = |c| style.is_separator(c);
    let name = text.strip_prefix(r"\\?\").unwrap_or(text);
    if name.len() == 2 && has_drive_prefix(name.as_bytes()) {
        return Some(PromptRoot::Drive(name));
    }
    let unc = if name.len() != text.len() {
        if name.is_empty() || name == "UNC" {
            return Some(PromptRoot::Server);
        }
        name.strip_prefix(r"UNC\")?
    } else {
        text.strip_prefix(sep)?.strip_prefix(sep)?
    };
    let (server, share) = unc.split_once(sep)?;
    if server.is_empty() || share.contains(sep) {
        return None;
    }
    if share.is_empty() {
        Some(PromptRoot::Server)
    } else {
        Some(PromptRoot::Share)
    }
}

/// The unshadowed part of a prompt path in the shown form, with a bare drive rooted.
/// A verbatim volume path keeps its native spelling.
#[must_use]
pub fn prompt_path_in(active: &str, style: Style) -> Cow<'_, str> {
    match prompt_root_in(active, style) {
        Some(PromptRoot::Drive(drive)) => Cow::Owned(format!("{drive}/")),
        _ => shown_in(active, style),
    }
}

#[must_use]
pub fn is_share_start_in(text: &str, style: Style) -> bool {
    let mut chars = text.chars();
    style == Style::Windows
        && chars.next().is_some_and(|c| style.is_separator(c))
        && chars.next().is_some_and(|c| style.is_separator(c))
        && chars.next().is_none()
}

#[must_use]
pub fn share_server_in(text: &str, style: Style) -> Option<String> {
    if style == Style::Unix {
        return None;
    }
    let shown = shown_in(text, style);
    let server = shown.strip_prefix("//")?.split('/').next()?;
    Some(server.to_ascii_lowercase())
}

/// WSL shares expose Linux files through Windows 9P, so listings use Unix columns.
#[must_use]
pub fn is_wsl_share_in(text: &str) -> bool {
    share_server_in(text, Style::Windows).is_some_and(|server| is_wsl_server(&server))
}

pub(crate) fn is_wsl_server(server: &str) -> bool {
    server.eq_ignore_ascii_case("wsl.localhost") || server.eq_ignore_ascii_case("wsl$")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(windows, feature = "sys"))]
    #[test]
    fn streamed_paths_use_the_system_drives_directory_before_release() {
        let launch = Path::new("D:/work");
        let system = Some(Path::new("C:/project"));
        assert_eq!(
            join_drive_relative(launch, Path::new("c:notes.txt"), system),
            Path::new("C:/project/notes.txt")
        );
        assert_eq!(
            join_drive_relative(launch, Path::new("D:notes.txt"), system),
            Path::new("D:/work/notes.txt")
        );
        let unresolved = Path::new("C:notes.txt");
        assert_eq!(
            join_drive_relative(launch, unresolved, Some(Path::new("C:"))),
            unresolved
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_drive_without_final_names_says_so() {
        let kind = |code| canonical_error(io::Error::from_raw_os_error(code)).kind();
        // ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED, ERROR_FILE_NOT_FOUND
        assert_eq!(kind(1), io::ErrorKind::Unsupported);
        assert_eq!(kind(50), io::ErrorKind::Unsupported);
        assert_eq!(kind(2), io::ErrorKind::NotFound);
    }

    const W: Style = Style::Windows;
    const U: Style = Style::Unix;

    #[test]
    fn a_volume_path_stays_native_after_the_file_prompt() {
        let name = r"\\?\Volume{00000000-0000-0000-0000-000000000001}\dir\a.txt";
        let prompt = prompt_path_in(name, W);
        let path = expand_tilde_in(Path::new(prompt.as_ref()), None, W);
        assert_eq!(path.as_os_str(), name);
        assert_eq!(into_shown(path.into_owned()).as_os_str(), name);
        let mut wide: Vec<_> = name.encode_utf16().collect();
        wide.push(0xD800);
        assert_eq!(shown_wide(&wide), wide);
    }

    #[test]
    fn a_volume_directory_keeps_its_separator_until_trimmed() {
        let root = r"\\?\Volume{00000000-0000-0000-0000-000000000001}\";
        let dir = format!("{root}new");
        let marked = format!("{dir}\\");
        assert_eq!(prompt_path_in(&format!("{dir}/"), W), marked);
        assert!(W.ends_with_separator(Path::new(&marked)));
        assert_eq!(W.with_trailing_separator(dir.clone()), marked);
        assert_eq!(W.with_trailing_separator(marked.clone()), marked);
        assert_eq!(shown_trimmed_in(&marked, W), dir);
        assert_eq!(shown_trimmed_in(root, W), root);
        assert!(!U.ends_with_separator(Path::new(&marked)));
        assert_eq!(shown_trimmed_in(&marked, U), marked);
    }

    #[test]
    fn wsl_share_paths_are_told_by_their_host() {
        for wsl in [
            r"\\wsl.localhost\Ubuntu\home\me",
            "//wsl$/Debian/etc",
            r"\\?\UNC\WSL.LOCALHOST\Ubuntu",
            "//wsl.localhost",
        ] {
            assert!(is_wsl_share_in(wsl), "{wsl}");
        }
        for other in [
            r"C:\Users\me",
            "//server/share/x",
            "//wsl.localhost.example/x",
            "/wsl.localhost/x",
        ] {
            assert!(!is_wsl_share_in(other), "{other}");
        }
    }

    #[test]
    fn a_windows_paths_units_are_shown_each_kept() {
        let wide = |text: &str| -> Vec<u16> { text.encode_utf16().collect() };
        assert_eq!(shown_wide(&wide(r"C:\a\b")), wide("C:/a/b"));
        assert_eq!(shown_wide(&wide(r"\\?\C:\x")), wide("C:/x"), "a verbatim path");
        assert_eq!(shown_wide(&wide("//?/UNC/srv/share/x")), wide("//srv/share/x"));
        assert_eq!(
            shown_wide(&wide(r"\\?\UNC\srv\share\x")),
            wide("//srv/share/x"),
            "a verbatim share"
        );
        let mut name = wide(r"C:\d\a");
        name.extend([0xD800, u16::from(b'b')]);
        let mut expected = wide("C:/d/a");
        expected.extend([0xD800, u16::from(b'b')]);
        assert_eq!(shown_wide(&name), expected);
    }

    #[test]
    fn lexical_normalization_keeps_drives_and_shares() {
        assert_eq!(lexical_in("/a/./b/../c", U), "/a/c");
        assert_eq!(lexical_in("/../a", U), "/a", "nothing above the root");
        assert_eq!(
            lexical_in("../a/./b/..", U),
            "../a",
            "a relative `..` with nothing before it stays"
        );
        assert_eq!(lexical_in("a/..", U), ".");
        assert_eq!(lexical_in(r"C:\a\.\b\..\c", W), "C:/a/c");
        assert_eq!(
            lexical_in("C:/../../a", W),
            "C:/a",
            "nothing above the drive's root"
        );
        assert_eq!(
            lexical_in(r"\\srv\share\a\..\..\b", W),
            "//srv/share/b",
            "nor above the share"
        );
        assert_eq!(lexical_in("//srv/share/", W), "//srv/share/");
        assert_eq!(lexical_in("C:a/../b", W), "C:b", "a drive's current directory");
        assert_eq!(lexical_in(r"C:\a\b\..\c", U), r"C:\a\b\..\c", "one name on Unix");
    }

    #[test]
    fn a_path_below_a_directory_is_its_rest() {
        assert_eq!(
            below(Path::new("/p/a/b"), Path::new("/p")),
            Some(PathBuf::from("a/b"))
        );
        assert_eq!(below(Path::new("/p"), Path::new("/p/")), Some(PathBuf::new()));
        assert_eq!(below(Path::new("/pa/b"), Path::new("/p")), None);
        let differs_in_case = below(Path::new("/P/a"), Path::new("/p"));
        if Style::HOST == Style::Windows {
            assert_eq!(differs_in_case, Some(PathBuf::from("a")));
            assert_eq!(
                below(Path::new(r"c:\src\Proj\a"), Path::new("C:/Src/proj")),
                Some(PathBuf::from("a"))
            );
            assert_eq!(
                below(
                    Path::new("//wsl.localhost/d/P/a"),
                    Path::new(r"\\wsl.localhost\d\p")
                ),
                None,
                "case counts on WSL's share"
            );
            assert_eq!(
                below(
                    Path::new("//wsl.localhost/d/p/a"),
                    Path::new(r"\\wsl.localhost\d\p")
                ),
                Some(PathBuf::from("a"))
            );
        } else {
            assert_eq!(differs_in_case, None, "case counts on Unix");
        }
        #[cfg(feature = "sys")]
        {
            let wsl =
                crate::remote::wsl::offered().then_some(("/wsl:d:/home/me/Proj/a", "/wsl:d:/home/me/proj"));
            for (path, dir) in [("/ssh:h:/home/me/Proj/a", "/ssh:h:/home/me/proj")]
                .into_iter()
                .chain(wsl)
            {
                assert!(crate::fs::ssh::is_remote(Path::new(dir)), "{dir}");
                assert_eq!(
                    below(Path::new(path), Path::new(dir)),
                    None,
                    "case counts in {dir}"
                );
            }
        }
    }

    #[test]
    fn a_path_on_disk_takes_the_real_spelling_of_the_same_place_only() {
        let typed_path = Path::new(r"c:\src\proj");
        let on_windows = Style::HOST == Style::Windows;
        let real = on_disk(typed_path, Path::new("C:/Src/proj"));
        assert_eq!(
            real,
            if on_windows {
                Path::new("C:/Src/proj")
            } else {
                typed_path
            }
        );
        assert_eq!(
            on_disk(typed_path, Path::new("D:/elsewhere/proj")),
            typed_path,
            "a junction"
        );
        let share = Path::new("//wsl.localhost/d/p");
        assert_eq!(
            on_disk(share, Path::new("//wsl.localhost/d/P")),
            share,
            "case counts on WSL's share"
        );
        let trailing = on_disk(Path::new("C:/src/"), Path::new("C:/Src"));
        assert_eq!(
            trailing,
            if on_windows {
                Path::new("C:/Src")
            } else {
                Path::new("C:/src/")
            }
        );
    }

    #[test]
    fn typed_names_restart_as_emacs_reads_them() {
        fn restarted(text: &str, style: Style) -> &str {
            &text[restart_in(text, style)..]
        }
        assert_eq!(restarted("/a/b//c/d", U), "/c/d");
        assert_eq!(restarted("/a/b/~/x", U), "~/x");
        assert_eq!(restarted("/a/b/~notes/x", U), "/a/b/~notes/x");
        assert_eq!(restarted(r"C:\a\~notes\x", W), r"C:\a\~notes\x");
        assert_eq!(restarted("//x", U), "/x");
        assert_eq!(restarted("/a/C:/x", U), "/a/C:/x", "a drive is a name on Unix");
        assert_eq!(
            restarted(r"C:\proj\C:\Users\me\notes.md", W),
            r"C:\Users\me\notes.md"
        );
        assert_eq!(restarted("C:/proj/d:/x", W), "d:/x");
        assert_eq!(restarted(r"C:\proj\~\x", W), r"~\x");
        assert_eq!(restarted("C:/proj//x", W), "/x");
        assert_eq!(
            restarted("//srv/share/x", W),
            "//srv/share/x",
            "a share's slashes stay"
        );
        assert_eq!(restarted("C:/proj/ab:c", W), "C:/proj/ab:c");
        assert_eq!(
            restarted(r"C:/proj/\\srv\share\x", W),
            r"\\srv\share\x",
            "a share pasted after the default directory"
        );
        assert_eq!(restarted("C:/proj///srv/share/x", W), "//srv/share/x");
    }

    #[test]
    fn a_new_windows_root_keeps_its_prefix_and_shadows_only_the_old_directory() {
        for (directory, typed, expected) in [
            ("d:/home/", "e:", "e:/"),
            ("d:/home/", "e:/", "e:/"),
            (r"D:\home\", r"E:\", "E:/"),
            ("d:/home/e:/", "//server/share", "//server/share"),
            (r"D:\home\E:\", r"\\server\share\", "//server/share/"),
            ("d:/home/", r"\\?\E:\dir", "E:/dir"),
            ("d:/home/", r"\\?\UNC\server\share", "//server/share"),
            (
                "d:/home/",
                r"\\?\Volume{00000000-0000-0000-0000-000000000001}\dir\",
                r"\\?\Volume{00000000-0000-0000-0000-000000000001}\dir\",
            ),
            (r"D:\家\", r"~\notes", "~/notes"),
        ] {
            let input = format!("{directory}{typed}");
            assert_eq!(restart_in(&input, W), directory.len(), "{input}");
            assert_eq!(
                prompt_path_in(&input[restart_in(&input, W)..], W),
                expected,
                "{input}"
            );
        }
        for relative in ["E:notes/", "ee:/", "1:/", "é:/"] {
            let input = format!("d:/home/{relative}");
            assert_eq!(restart_in(&input, W), 0, "{input}");
        }
        for typed in ["e:", "C:/", r"E:\", r"\\server\share", r"\\?\E:\"] {
            let input = format!("/home/{typed}");
            assert_eq!(restart_in(&input, U), 0, "{typed}");
            assert_eq!(prompt_path_in(&input, U), input, "{typed}");
        }
    }
}
